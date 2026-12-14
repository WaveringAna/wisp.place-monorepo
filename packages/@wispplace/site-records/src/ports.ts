/**
 * The two ports the library writes through. Adapters live with their runtime:
 * one over `@atproto/api` Agent in main-app, one over an atcute client in the
 * dashboard. Nothing here names a transport type.
 */

export type SiteCollection = 'place.wisp.fs' | 'place.wisp.subfs' | 'place.wisp.settings'

export interface RequestOptions {
	signal?: AbortSignal
}

export interface StoredRecord {
	cid: string
	/**
	 * The record value. Blob refs inside it use the adapter's representation, the
	 * same one {@link SiteRepo.uploadBlob} returns: `BlobRef` instances for
	 * `@atproto/api`, plain `{ $type: 'blob', ref: { $link }, ... }` JSON for atcute.
	 */
	value: unknown
}

export interface WrittenRecord {
	uri: string
	cid: string
}

export interface UploadedBlob<Blob> {
	/** The blob ref to put in a record, in the adapter's representation. */
	blob: Blob
	/** The blob's CID as a string, as the PDS reported it. */
	cid: string
}

/**
 * Read access to one repository. Errors are thrown as-is: the library reads
 * `status` (HTTP status) and `error` (XRPC error name, e.g. `RecordNotFound`,
 * `InvalidSwap`) from whatever is thrown, so adapters need not wrap them;
 * {@link RepoError} is there for adapters whose errors carry neither.
 *
 * `Blob` is the blob ref representation found in record values.
 */
export interface SiteRepoReader<Blob> {
	/** The repository DID. */
	readonly did: string
	/** Throws with `error: 'RecordNotFound'` when the record does not exist. */
	getRecord(collection: SiteCollection, rkey: string, options?: RequestOptions): Promise<StoredRecord>
	/** Phantom: ties the reader to its blob representation. Never read. */
	readonly blobRepresentation?: Blob
}

export interface PutRecordOptions extends RequestOptions {
	/**
	 * Compare-and-swap on the record's current CID. `null` means the record must
	 * not exist yet; omitted means no check.
	 */
	swapRecord?: string | null
}

export interface DeleteRecordOptions extends RequestOptions {
	/** Delete only while the record still has this CID. */
	swapRecord?: string
}

/** Read and write access to the repository the session owns. */
export interface SiteRepo<Blob> extends SiteRepoReader<Blob> {
	putRecord(
		collection: SiteCollection,
		rkey: string,
		record: object,
		options?: PutRecordOptions,
	): Promise<WrittenRecord>
	/** Succeeds when the record is already gone. */
	deleteRecord(collection: SiteCollection, rkey: string, options?: DeleteRecordOptions): Promise<void>
	/** `mimeType` is the Content-Type to upload with. */
	uploadBlob(bytes: Uint8Array, mimeType: string, options?: RequestOptions): Promise<UploadedBlob<Blob>>
}

/** Blob downloads from a repository (`com.atproto.sync.getBlob`); copySite reads its source through it. */
export interface SiteBlobSource {
	getBlob(cid: string, options?: RequestOptions): Promise<Uint8Array>
}

/** An error an adapter may throw when its transport's errors carry no `status`/`error`. */
export class RepoError extends Error {
	readonly status?: number
	readonly error?: string

	constructor(init: { status?: number; error?: string; message?: string; cause?: unknown }) {
		super(init.message ?? init.error ?? 'Repository request failed', { cause: init.cause })
		this.name = 'RepoError'
		if (init.status !== undefined) this.status = init.status
		if (init.error !== undefined) this.error = init.error
	}
}

/**
 * Gzip and SHA-256, which the runtime provides: node zlib and crypto on the
 * server, the browser's own on the dashboard.
 *
 * `gzip` decides blob bytes and therefore CIDs. Unchanged files are only reused
 * across deploys when every client produces the same bytes for the same input:
 * zlib level 9 (`GZIP_COMPRESSION_LEVEL`), default strategy and window, with
 * the gzip header Node writes (no name, mtime 0, OS byte as Node sets it).
 */
export interface SiteCodec {
	gzip(bytes: Uint8Array): Promise<Uint8Array>
	sha256(bytes: Uint8Array): Promise<Uint8Array>
}
