/**
 * Gzip policy that runs anywhere (no node built-ins, no mime-db): which files a
 * deploy compresses, and which compressed types count as text for the base64
 * upload fallback.
 */

/**
 * MIME type prefixes a deploy gzips (text-based web assets and uncompressed
 * audio). Matched with a case-sensitive `startsWith`, so parameters such as
 * `; charset=utf-8` still match.
 */
export const GZIP_COMPRESSIBLE_MIME_PREFIXES: readonly string[] = [
	'text/html',
	'text/css',
	'text/javascript',
	'application/javascript',
	'application/json',
	'image/svg+xml',
	'text/xml',
	'application/xml',
	'text/plain',
	'application/x-javascript',
	// Uncompressed audio formats (WAV, AIFF, etc.)
	'audio/wav',
	'audio/wave',
	'audio/x-wav',
	'audio/aiff',
	'audio/x-aiff',
]

/**
 * Determine if a file should be gzip compressed based on its MIME type and filename
 */
export function shouldCompressFile(mimeType: string, fileName?: string): boolean {
	// Never compress _redirects file - it needs to be plain text for the hosting service
	if (fileName && (fileName.endsWith('/_redirects') || fileName === '_redirects')) {
		return false
	}
	return GZIP_COMPRESSIBLE_MIME_PREFIXES.some((type) => mimeType.startsWith(type))
}

/**
 * Determines if a MIME type should benefit from gzip compression.
 * Returns true for text-based web assets (HTML, CSS, JS, JSON, XML, SVG).
 * Returns false for already-compressed formats (images, video, audio, PDFs).
 */
export function shouldCompressMimeType(mimeType: string | undefined): boolean {
	if (!mimeType) return false

	const mime = mimeType.toLowerCase()

	// Text-based web assets and uncompressed audio that benefit from compression
	const compressibleTypes = [
		'text/html',
		'text/css',
		'text/javascript',
		'application/javascript',
		'application/x-javascript',
		'text/xml',
		'application/xml',
		'application/json',
		'text/plain',
		'image/svg+xml',
		// Uncompressed audio formats
		'audio/wav',
		'audio/wave',
		'audio/x-wav',
		'audio/aiff',
		'audio/x-aiff',
	]

	if (compressibleTypes.some((type) => mime === type || mime.startsWith(type))) {
		return true
	}

	// Already-compressed formats that should NOT be double-compressed
	const alreadyCompressedPrefixes = [
		'video/',
		'audio/',
		'image/',
		'application/pdf',
		'application/zip',
		'application/gzip',
	]

	if (alreadyCompressedPrefixes.some((prefix) => mime.startsWith(prefix))) {
		return false
	}

	// Default to not compressing for unknown types
	return false
}

/** MIME types in the gzip domain that mime-db marks with a UTF-8 charset outside `text/*`. */
const UTF8_NON_TEXT_TYPES = new Set(['application/javascript', 'application/json'])

/** The same type extraction mime-types applies before its mime-db lookup. */
const EXTRACT_TYPE = /^\s*([^;\s]*)(?:;|\s|$)/

/**
 * `isTextMimeType` (mime-types `charsets.lookup(type) === 'UTF-8'`) for the MIME
 * types {@link shouldCompressFile} accepts, without bundling mime-db. Inside that
 * domain mime-db gives a charset only to text/css, text/javascript,
 * application/javascript and application/json (all UTF-8), and mime-types
 * defaults every other `text/*` to UTF-8, so the lookup reduces to this.
 * Undefined outside the domain: use `isTextMimeType` there.
 * `compression-policy.test.ts` checks it against mime-types for every mime-db
 * type in the domain.
 */
export function isTextMimeTypeInGzipDomain(mimeType: string): boolean {
	const type = EXTRACT_TYPE.exec(mimeType)?.[1]?.toLowerCase()
	if (!type) return false
	return type.startsWith('text/') || UTF8_NON_TEXT_TYPES.has(type)
}
