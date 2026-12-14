import { computeCIDFromDigest, extractBlobCid } from '@wispplace/atproto-utils/blob-ref'
import type { JsonBlobRef } from '@wispplace/fs-utils/site-tree'
import type {
	DeleteRecordOptions,
	PutRecordOptions,
	RequestOptions,
	SiteBlobSource,
	SiteCollection,
	SiteRepo,
	StoredRecord,
	UploadedBlob,
	WrittenRecord,
} from './ports'
import { RepoError } from './ports'

/**
 * An in-memory repository for tests of code built on this library, with the
 * PDS behaviour the library relies on: records stored as JSON (what a client
 * reads back is a copy, never the object it wrote), `RecordNotFound` and
 * `InvalidSwap` errors with the reference PDS's statuses, compare-and-swap
 * including `swapRecord: null`, idempotent deletes, blob refs in the plain JSON
 * form, and `BlobNotFound` when a record references a blob the repo never got.
 * `intercept` sees every call before it runs and may throw or wait to inject
 * faults.
 */
export type MemoryRepoCall =
	| { op: 'getRecord'; collection: SiteCollection; rkey: string }
	| { op: 'putRecord'; collection: SiteCollection; rkey: string; record: unknown; swapRecord?: string | null }
	| { op: 'deleteRecord'; collection: SiteCollection; rkey: string; swapRecord?: string }
	| { op: 'uploadBlob'; mimeType: string; size: number; bytes: Uint8Array }
	| { op: 'getBlob'; cid: string }

export class MemoryRepo implements SiteRepo<JsonBlobRef>, SiteBlobSource {
	readonly records = new Map<string, { cid: string; json: string }>()
	readonly blobs = new Map<string, { bytes: Uint8Array; mimeType: string }>()
	readonly calls: MemoryRepoCall[] = []
	intercept?: (call: MemoryRepoCall) => void | Promise<void>
	private sequence = 0

	constructor(readonly did: string) {}

	private async enter(call: MemoryRepoCall): Promise<void> {
		this.calls.push(call)
		await this.intercept?.(call)
	}

	private key(collection: string, rkey: string): string {
		return `${collection}/${rkey}`
	}

	/** The stored value of a record, parsed, or undefined. */
	value(collection: SiteCollection, rkey: string): any {
		const record = this.records.get(this.key(collection, rkey))
		return record ? JSON.parse(record.json) : undefined
	}

	/** Rkeys stored in `collection`. */
	rkeys(collection: SiteCollection): string[] {
		const prefix = `${collection}/`
		return [...this.records.keys()].filter((key) => key.startsWith(prefix)).map((key) => key.slice(prefix.length))
	}

	callsOf<Op extends MemoryRepoCall['op']>(op: Op): Array<Extract<MemoryRepoCall, { op: Op }>> {
		return this.calls.filter((call): call is Extract<MemoryRepoCall, { op: Op }> => call.op === op)
	}

	async getRecord(collection: SiteCollection, rkey: string, _options?: RequestOptions): Promise<StoredRecord> {
		await this.enter({ op: 'getRecord', collection, rkey })
		const record = this.records.get(this.key(collection, rkey))
		if (!record) throw new RepoError({ status: 400, error: 'RecordNotFound' })
		return { cid: record.cid, value: JSON.parse(record.json) }
	}

	async putRecord(
		collection: SiteCollection,
		rkey: string,
		record: object,
		options: PutRecordOptions = {},
	): Promise<WrittenRecord> {
		const json = JSON.stringify(record)
		await this.enter({ op: 'putRecord', collection, rkey, record: JSON.parse(json), swapRecord: options.swapRecord })
		const key = this.key(collection, rkey)
		const current = this.records.get(key)
		if (options.swapRecord !== undefined && (current?.cid ?? null) !== options.swapRecord) {
			throw new RepoError({ status: 400, error: 'InvalidSwap' })
		}
		for (const cid of referencedBlobCids(JSON.parse(json))) {
			if (!this.blobs.has(cid)) throw new RepoError({ status: 400, error: 'BlobNotFound' })
		}
		const cid = `bafyrecord${++this.sequence}`
		this.records.set(key, { cid, json })
		return { uri: `at://${this.did}/${collection}/${rkey}`, cid }
	}

	async deleteRecord(collection: SiteCollection, rkey: string, options: DeleteRecordOptions = {}): Promise<void> {
		await this.enter({ op: 'deleteRecord', collection, rkey, swapRecord: options.swapRecord })
		const key = this.key(collection, rkey)
		const current = this.records.get(key)
		if (options.swapRecord !== undefined && current?.cid !== options.swapRecord) {
			throw new RepoError({ status: 400, error: 'InvalidSwap' })
		}
		this.records.delete(key)
	}

	async uploadBlob(bytes: Uint8Array, mimeType: string, _options?: RequestOptions): Promise<UploadedBlob<JsonBlobRef>> {
		const copy = new Uint8Array(bytes)
		await this.enter({ op: 'uploadBlob', mimeType, size: copy.byteLength, bytes: copy })
		const cid = await blobCid(copy)
		if (!this.blobs.has(cid)) this.blobs.set(cid, { bytes: copy, mimeType })
		return { blob: { $type: 'blob', ref: { $link: cid }, mimeType, size: copy.byteLength }, cid }
	}

	async getBlob(cid: string, _options?: RequestOptions): Promise<Uint8Array> {
		await this.enter({ op: 'getBlob', cid })
		const blob = this.blobs.get(cid)
		if (!blob) throw new RepoError({ status: 400, error: 'BlobNotFound' })
		return new Uint8Array(blob.bytes)
	}
}

/** The raw-codec CIDv1 of `bytes`, as a PDS computes it. */
export async function blobCid(bytes: Uint8Array): Promise<string> {
	const digest = await crypto.subtle.digest('SHA-256', bytes as Uint8Array<ArrayBuffer>)
	return computeCIDFromDigest(new Uint8Array(digest))
}

/** CIDs of every `{ $type: 'blob' }` value inside a JSON record. */
export function referencedBlobCids(value: unknown): string[] {
	if (Array.isArray(value)) return value.flatMap(referencedBlobCids)
	if (!value || typeof value !== 'object') return []
	if ((value as { $type?: unknown }).$type === 'blob') {
		const cid = extractBlobCid(value)
		return cid ? [cid] : []
	}
	return Object.values(value).flatMap(referencedBlobCids)
}
