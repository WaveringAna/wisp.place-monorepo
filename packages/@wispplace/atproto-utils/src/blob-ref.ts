import * as mf from 'multiformats'
import { CID } from 'multiformats/cid'
import * as raw from 'multiformats/codecs/raw'
import { sha256 } from 'multiformats/hashes/sha2'

/**
 * Blob reference helpers that run anywhere: no node built-ins, no `@atproto/api`
 * runtime. A blob ref arrives in one of two shapes: an `@atproto/api` `BlobRef`
 * instance (`ref` is a `CID`) on the server, or the plain JSON form
 * `{ $type: 'blob', ref: { $link }, mimeType, size }` from a browser client.
 * Legacy records may also carry the untyped `{ cid, mimeType }` form.
 */

/** Build the AT Protocol raw blob CID (CIDv1, raw codec) from a SHA-256 digest. */
export function computeCIDFromDigest(hash: Uint8Array): string {
	if (hash.byteLength !== 32) throw new Error('Expected a SHA-256 digest')
	return CID.createV1(raw.code, mf.digest.create(sha256.code, hash)).toString()
}

interface IpldLink {
	$link: string
}

function isObject(value: unknown): value is Record<string, unknown> {
	return typeof value === 'object' && value !== null
}

function isIpldLink(value: unknown): value is IpldLink {
	return isObject(value) && typeof value.$link === 'string'
}

/** Extract the CID string from a blob reference in any of its shapes. */
export function extractBlobCid(blobRef: unknown): string | null {
	if (isIpldLink(blobRef)) return blobRef.$link
	if (!isObject(blobRef)) return null
	if ('ref' in blobRef) {
		const cid = CID.asCID(blobRef.ref)
		if (cid) return cid.toString()
		if (isIpldLink(blobRef.ref)) return blobRef.ref.$link
	}
	if (typeof blobRef.cid === 'string') return blobRef.cid
	return null
}

/** The stored MIME type of a blob reference, when it carries one. */
export function extractBlobMimeType(blobRef: unknown): string | null {
	return isObject(blobRef) && typeof blobRef.mimeType === 'string' ? blobRef.mimeType : null
}

/** The byte size of a blob reference, when it carries one. */
export function extractBlobSize(blobRef: unknown): number | null {
	return isObject(blobRef) && typeof blobRef.size === 'number' ? blobRef.size : null
}

/** The structural part of a site directory that blob maps read. */
export interface BlobTreeDirectory<Blob> {
	entries: ReadonlyArray<{ name: string; node: BlobTreeNode<Blob> | { $type: string } }>
}

type BlobTreeNode<Blob> =
	| { type: 'file'; blob: Blob }
	| ({ type: 'directory' } & BlobTreeDirectory<Blob>)
	| { type: 'subfs'; subject: string }

/**
 * Map every file path in a directory tree to its blob ref and CID. SubFS nodes
 * are not followed: their records hold their own files. Works for both blob ref
 * shapes, so the returned `blobRef` keeps whatever representation the tree had.
 */
export function extractBlobMap<Blob>(
	directory: BlobTreeDirectory<Blob>,
	currentPath = '',
): Map<string, { blobRef: Blob; cid: string }> {
	const blobMap = new Map<string, { blobRef: Blob; cid: string }>()
	collectBlobs(directory, currentPath, blobMap)
	return blobMap
}

function collectBlobs<Blob>(
	directory: BlobTreeDirectory<Blob>,
	currentPath: string,
	blobMap: Map<string, { blobRef: Blob; cid: string }>,
): void {
	for (const entry of directory.entries) {
		const fullPath = currentPath ? `${currentPath}/${entry.name}` : entry.name
		const node = entry.node
		if (!('type' in node)) continue
		if (node.type === 'file') {
			const cid = extractBlobCid(node.blob)
			if (cid) blobMap.set(fullPath, { blobRef: node.blob, cid })
		} else if (node.type === 'directory') {
			collectBlobs(node, fullPath, blobMap)
		}
	}
}
