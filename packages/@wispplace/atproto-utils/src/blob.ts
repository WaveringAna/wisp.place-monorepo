import { createHash } from 'node:crypto'
import { computeCIDFromDigest } from './blob-ref'

export {
	type BlobTreeDirectory,
	computeCIDFromDigest,
	extractBlobCid,
	extractBlobMap,
	extractBlobMimeType,
	extractBlobSize,
} from './blob-ref'

/**
 * Compute the CID (Content Identifier) of blob content the way AT Protocol does:
 * CIDv1, raw codec, SHA-256. Node-only; browser code hashes through its own
 * digest and calls {@link computeCIDFromDigest}.
 */
export function computeCID(content: Uint8Array): string {
	return computeCIDFromDigest(createHash('sha256').update(content).digest())
}
