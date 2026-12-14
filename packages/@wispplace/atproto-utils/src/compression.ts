import { gzipSync } from 'node:zlib'
import { charsets } from 'mime-types'

export {
	GZIP_COMPRESSIBLE_MIME_PREFIXES,
	isTextMimeTypeInGzipDomain,
	shouldCompressFile,
	shouldCompressMimeType,
} from './compression-policy'

/**
 * Returns true if the given MIME type is a text-based type (charset UTF-8).
 * Uses mime-types library instead of a hardcoded list.
 */
export function isTextMimeType(mimeType: string): boolean {
	return charsets.lookup(mimeType) === 'UTF-8'
}

/**
 * Compress a file using gzip with deterministic output
 */
export function compressFile(content: Buffer): Buffer {
	return gzipSync(content, {
		level: 9,
	})
}
