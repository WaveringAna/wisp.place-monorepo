import { isTextMimeTypeInGzipDomain, shouldCompressFile } from '@wispplace/atproto-utils/compression-policy'

/**
 * Largest file the deploy gzips. Compression holds input and output in memory
 * at once; above this a file is stored uncompressed rather than briefly
 * doubling a large buffer (the server reads uploads one at a time for the same
 * reason).
 */
export const MAX_GZIP_INPUT_BYTES = 16 * 1024 * 1024

const OCTET_STREAM = 'application/octet-stream'

/** Whether a deploy stores this file gzip-compressed. `_redirects` never is: hosting parses it as text. */
export function shouldGzip(file: { path: string; mimeType: string; size: number }): boolean {
	return shouldCompressFile(file.mimeType, file.path) && file.size <= MAX_GZIP_INPUT_BYTES
}

/**
 * Whether the base64 fallback re-uploads this file. Only gzip-compressed text:
 * the fallback exists for PDSes that reject or mangle such blobs when their
 * bytes are sniffed, and base64 text survives that.
 */
export function base64FallbackEligible(file: { path: string; mimeType: string; size: number }): boolean {
	return shouldGzip(file) && isTextMimeTypeInGzipDomain(file.mimeType)
}

/**
 * The Content-Type a blob is uploaded with. Compressed bytes are not of their
 * original type. HTML, even uncompressed (over {@link MAX_GZIP_INPUT_BYTES}),
 * is never uploaded as `text/html`: the upload path has done this since PDS
 * MIME sniffing first broke uploads (b3d1c65), and a PDS that serves blobs
 * from its own origin should not be handed pages. The record keeps the
 * original type in the file node's `mimeType` when compressed.
 */
export function blobUploadMimeType(mimeType: string, compressed: boolean): string {
	return compressed || mimeType.startsWith('text/html') ? OCTET_STREAM : mimeType
}

const BASE64_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'

/** Standard padded base64 of `bytes`, as ASCII bytes (what `Buffer.from(b64, 'ascii')` gives). */
export function base64Bytes(bytes: Uint8Array): Uint8Array {
	const out = new Uint8Array(Math.ceil(bytes.length / 3) * 4)
	let o = 0
	for (let i = 0; i < bytes.length; i += 3) {
		const a = bytes[i]!
		const b = i + 1 < bytes.length ? bytes[i + 1]! : 0
		const c = i + 2 < bytes.length ? bytes[i + 2]! : 0
		const triple = (a << 16) | (b << 8) | c
		out[o++] = BASE64_ALPHABET.charCodeAt((triple >> 18) & 63)
		out[o++] = BASE64_ALPHABET.charCodeAt((triple >> 12) & 63)
		out[o++] = i + 1 < bytes.length ? BASE64_ALPHABET.charCodeAt((triple >> 6) & 63) : 61
		out[o++] = i + 2 < bytes.length ? BASE64_ALPHABET.charCodeAt(triple & 63) : 61
	}
	return out
}
