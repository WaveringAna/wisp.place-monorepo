import { DEFAULT_IGNORE_PATTERNS, MAX_FILE_COUNT, MAX_FILE_SIZE } from '@wispplace/constants/limits'
import { normalizeSitePath } from '@wispplace/fs-utils/path'
import ignore, { type Ignore } from 'ignore'
import { invalid, SiteRecordsError } from './errors'

/** What the library reads a file's bytes through: a DOM or Bun `File` fits. */
export interface SiteFileSource {
	arrayBuffer(): Promise<ArrayBuffer>
	text(): Promise<string>
}

/** A file that passed {@link prepareSiteFiles}: canonical path, trusted size and MIME type. */
export interface SiteFile {
	/** Canonical site-relative path. */
	readonly path: string
	/** Logical (uncompressed) size in bytes; reading must yield exactly this many. */
	readonly size: number
	/** The type the file was offered with, or `application/octet-stream` when unusable. */
	readonly mimeType: string
	readonly source: SiteFileSource
}

export interface PrepareSiteFilesLimits {
	/** Logical bytes the whole site may hold (the account's quota). */
	maxTotalBytes: number
	/** Defaults to `MAX_FILE_COUNT`. */
	maxFileCount?: number
	/** Defaults to `MAX_FILE_SIZE`. */
	maxFileSize?: number
}

export interface SkippedFile {
	/** Display-safe label (see {@link displayLabel}). */
	name: string
	reason: 'matched ignore pattern'
}

export interface SelectedSiteFiles {
	files: SiteFile[]
	/** The first {@link MAX_SKIPPED_FILES_REPORTED} skipped files. */
	skipped: SkippedFile[]
	/** How many files were skipped in all. */
	skippedCount: number
}

export const MAX_SKIPPED_FILES_REPORTED = 50
export const MAX_WISPIGNORE_BYTES = 64 * 1024
export const MAX_WISPIGNORE_PATTERNS = 1_000
const MAX_LABEL_LENGTH = 160

// `__subfs_*` entry names are how split manifests splice SubFS records into a
// directory; a user file with that name would be indistinguishable from one.
// The others would become prototype keys in any consumer that indexes a tree
// by path into a plain object.
const RESERVED_SEGMENTS = new Set(['__proto__', 'constructor', 'prototype'])

/** A site rkey the dashboard accepts: the record-key characters, never a path. */
export function isValidSiteName(siteName: string): boolean {
	if (!siteName || typeof siteName !== 'string') return false
	if (siteName.length < 1 || siteName.length > 512) return false
	if (siteName === '.' || siteName === '..') return false
	if (siteName.includes('/') || siteName.includes('\\') || siteName.includes('\0')) return false
	return /^[a-zA-Z0-9._~:-]+$/.test(siteName)
}

/** A path shortened for progress and skipped-file reports. */
export function displayLabel(path: string): string {
	if (path.length <= MAX_LABEL_LENGTH) return path
	return `${path.slice(0, 120)}…${path.slice(-24)}`
}

interface RawFile {
	source: SiteFileSource
	rawPath: string
	fromDirectoryPicker: boolean
	mimeType: string
	size: number
}

function hasAsciiControlCharacter(value: string): boolean {
	for (const character of value) {
		const codePoint = character.codePointAt(0) ?? 0
		if (codePoint < 32 || codePoint === 127) return true
	}
	return false
}

function safeMimeType(type: unknown): string {
	if (typeof type !== 'string' || type.length === 0 || type.length > 255 || hasAsciiControlCharacter(type)) {
		return 'application/octet-stream'
	}
	return type
}

interface FileLike extends SiteFileSource {
	name: string
	size: number
	type?: unknown
	webkitRelativePath?: unknown
}

function asFileLike(candidate: unknown): FileLike | null {
	if (!candidate || typeof candidate !== 'object') return null
	const file = candidate as FileLike
	if (typeof file.arrayBuffer !== 'function' || typeof file.name !== 'string' || typeof file.size !== 'number') {
		return null
	}
	return file
}

function rawFile(candidate: unknown): RawFile {
	const file = asFileLike(candidate)
	if (!file) throw invalid('not_a_file')
	// A directory picker reports the path under the chosen folder; a plain
	// multipart part carries the whole path in its file name.
	const relative = file.webkitRelativePath
	const fromDirectoryPicker = typeof relative === 'string' && relative.length > 0
	const path = fromDirectoryPicker ? (relative as string) : file.name
	if (typeof path !== 'string') throw invalid('missing_path')
	const normalized = normalizeSitePath(path)
	if (!normalized || normalized !== path) throw invalid('unsupported_path')
	if (!Number.isSafeInteger(file.size) || file.size < 0) throw invalid('bad_size')
	return { source: file, rawPath: normalized, fromDirectoryPicker, mimeType: safeMimeType(file.type), size: file.size }
}

/**
 * The folder a directory picker put every file under, which is not part of the
 * site. Only stripped when every path came from a picker: a plain file name
 * that happens to share a prefix is the user's own structure.
 */
function sharedPickerRoot(files: readonly RawFile[]): string | null {
	const first = files[0]
	if (!first || files.some((file) => !file.fromDirectoryPicker || !file.rawPath.includes('/'))) return null
	const root = first.rawPath.slice(0, first.rawPath.indexOf('/'))
	return files.every((file) => file.rawPath.startsWith(`${root}/`)) ? root : null
}

function isReservedSegment(segment: string): boolean {
	// NFKC folds look-alikes such as fullwidth underscores onto the reserved names.
	const normalized = segment.normalize('NFKC').toLowerCase()
	return normalized.startsWith('__subfs_') || RESERVED_SEGMENTS.has(normalized)
}

function assertCanonicalPath(path: string): void {
	const normalized = normalizeSitePath(path)
	if (!normalized || normalized !== path) throw invalid('unsupported_path')
	if (normalized.split('/').some(isReservedSegment)) throw invalid('reserved_path')
}

function canonicalPath(file: RawFile, sharedRoot: string | null): string {
	const path = sharedRoot ? file.rawPath.slice(sharedRoot.length + 1) : file.rawPath
	assertCanonicalPath(path)
	return path
}

function assertNoPathCollisions(paths: readonly string[]): void {
	const sorted = [...paths].sort()
	for (let index = 1; index < sorted.length; index++) {
		const previous = sorted[index - 1]!
		const current = sorted[index]!
		if (current === previous || current.startsWith(`${previous}/`)) throw invalid('duplicate_path')
	}
}

/**
 * Every path canonical, none reserved, none colliding with another (equal, or
 * a file where another needs a folder). {@link prepareSiteFiles} guarantees
 * this; deploySite checks it again for callers that build `SiteFile`s themselves.
 */
export function assertSitePaths(paths: readonly string[]): void {
	for (const path of paths) assertCanonicalPath(path)
	assertNoPathCollisions(paths)
}

function tooLarge(): SiteRecordsError {
	return new SiteRecordsError('too_large')
}

/**
 * Validate offered files before any body is read: count, per-file and total
 * logical size, path syntax, reserved names, collisions. `candidates` is
 * untrusted (multipart values, a FileList): anything that is not file-like is
 * rejected. The count is checked before any candidate is touched.
 */
export function prepareSiteFiles(candidates: readonly unknown[], limits: PrepareSiteFilesLimits): SiteFile[] {
	const { maxTotalBytes, maxFileCount = MAX_FILE_COUNT, maxFileSize = MAX_FILE_SIZE } = limits
	if (!Number.isSafeInteger(maxTotalBytes) || maxTotalBytes < 0) throw invalid('quota')
	if (candidates.length > maxFileCount) throw tooLarge()

	let totalSize = 0
	const rawFiles: RawFile[] = []
	for (const candidate of candidates) {
		const file = rawFile(candidate)
		if (file.size > maxFileSize || file.size > maxTotalBytes - totalSize) throw tooLarge()
		totalSize += file.size
		rawFiles.push(file)
	}

	const sharedRoot = sharedPickerRoot(rawFiles)
	const files = rawFiles.map(
		(file): SiteFile => ({
			path: canonicalPath(file, sharedRoot),
			size: file.size,
			mimeType: file.mimeType,
			source: file.source,
		}),
	)
	assertNoPathCollisions(files.map((file) => file.path))
	return files
}

/** Lines of a `.wispignore`: trimmed, without blanks and `#` comments. */
export function parseWispignore(content: string): string[] {
	return content
		.split('\n')
		.map((line) => line.trim())
		.filter((line) => line && !line.startsWith('#'))
}

async function customIgnorePatterns(files: readonly SiteFile[]): Promise<string[]> {
	const ignoreFile = files.find((file) => file.path === '.wispignore')
	if (!ignoreFile) return []
	if (ignoreFile.size > MAX_WISPIGNORE_BYTES) throw invalid('wispignore_too_large')
	let patterns: string[]
	try {
		patterns = parseWispignore(await ignoreFile.source.text())
	} catch {
		throw invalid('wispignore_unreadable')
	}
	if (patterns.length > MAX_WISPIGNORE_PATTERNS) throw invalid('wispignore_too_many_patterns')
	return patterns
}

function matchers(patterns: string[]): { enforced: Ignore; requested: Ignore } {
	try {
		return {
			enforced: ignore().add(DEFAULT_IGNORE_PATTERNS),
			requested: ignore().add(DEFAULT_IGNORE_PATTERNS).add(patterns),
		}
	} catch {
		throw invalid('wispignore_unreadable')
	}
}

function isWispignore(path: string): boolean {
	return path === '.wispignore' || path.endsWith('/.wispignore')
}

/**
 * Drop the files a site never publishes. The root `.wispignore` adds patterns;
 * the default patterns (VCS folders, `.env`, `node_modules`, ...) are matched
 * on their own as well, so a `!pattern` in `.wispignore` can narrow its own
 * rules but never re-include a default. No `.wispignore` at any depth is
 * published.
 */
export async function selectSiteFiles(files: readonly SiteFile[]): Promise<SelectedSiteFiles> {
	const { enforced, requested } = matchers(await customIgnorePatterns(files))
	const selected: SiteFile[] = []
	const skipped: SkippedFile[] = []
	let skippedCount = 0
	for (const file of files) {
		if (isWispignore(file.path) || enforced.ignores(file.path) || requested.ignores(file.path)) {
			skippedCount++
			if (skipped.length < MAX_SKIPPED_FILES_REPORTED) {
				skipped.push({ name: displayLabel(file.path), reason: 'matched ignore pattern' })
			}
		} else {
			selected.push(file)
		}
	}
	return { files: selected, skipped, skippedCount }
}
