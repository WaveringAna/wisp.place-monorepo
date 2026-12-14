import type { BlobRef } from '@atproto/api'
import { extractBlobCid } from '@wispplace/atproto-utils/blob-ref'
import type { Directory, Entry, File } from '@wispplace/lexicons/types/place/wisp/fs'
import type { FsDirectory, FsDirectoryNode, FsFileNode } from './site-tree'

export interface UploadedFile {
	name: string
	/** The bytes as uploaded. `Uint8Array` so this module type-checks in a browser project; a Node Buffer is one. */
	content: Uint8Array
	mimeType: string
	size: number
	compressed?: boolean
	base64Encoded?: boolean
	originalMimeType?: string
}

export interface FileUploadResult {
	hash: string
	blobRef: BlobRef
	encoding?: 'gzip'
	mimeType?: string
	base64: boolean
}

export interface ProcessedDirectory {
	directory: Directory
	fileCount: number
}

export interface ProcessUploadedFilesOptions {
	/**
	 * Skip path normalization (stripping first folder segment).
	 * Use true for CLI where paths are already relative to site directory.
	 * Use false (default) for web uploads where paths include the folder name.
	 */
	skipNormalization?: boolean
}

/** One file of a site tree: its canonical site path and its finished node. */
export interface SiteTreeFile<Blob> {
	path: string
	node: FsFileNode<Blob>
}

/**
 * Build a `place.wisp.fs` directory tree from canonical file paths. Entry order
 * is part of the record, so it is fixed: root files first, in input order; then
 * each file's directory, in the order directories first hold a file, receives
 * all of its files at once, its missing ancestors appended to their parents as
 * it is reached. Throws on a duplicate path or a file used as a directory;
 * callers validate paths first.
 */
export function buildSiteDirectory<Blob>(files: readonly SiteTreeFile<Blob>[]): FsDirectoryNode<Blob> {
	const root: FsDirectoryNode<Blob> = { $type: 'place.wisp.fs#directory', type: 'directory', entries: [] }
	const filesByDirectory = new Map<string, Array<{ name: string; node: FsFileNode<Blob> }>>()
	for (const file of files) {
		const slash = file.path.lastIndexOf('/')
		if (slash === -1) {
			addEntry(root, file.path, file.node)
			continue
		}
		const directory = file.path.slice(0, slash)
		const group = filesByDirectory.get(directory) ?? []
		group.push({ name: file.path.slice(slash + 1), node: file.node })
		filesByDirectory.set(directory, group)
	}
	for (const [directoryPath, group] of filesByDirectory) {
		let directory = root
		for (const segment of directoryPath.split('/')) directory = childDirectory(directory, segment)
		for (const file of group) addEntry(directory, file.name, file.node)
	}
	return root
}

function addEntry<Blob>(directory: FsDirectory<Blob>, name: string, node: FsFileNode<Blob>): void {
	if (directory.entries.some((entry) => entry.name === name)) throw new Error('Duplicate path in site tree')
	directory.entries.push({ name, node })
}

function childDirectory<Blob>(directory: FsDirectory<Blob>, name: string): FsDirectoryNode<Blob> {
	const existing = directory.entries.find((entry) => entry.name === name)
	if (existing) {
		if ('type' in existing.node && existing.node.type === 'directory') return existing.node
		throw new Error('A file is used as a directory in site tree')
	}
	const created: FsDirectoryNode<Blob> = { $type: 'place.wisp.fs#directory', type: 'directory', entries: [] }
	directory.entries.push({ name, node: created })
	return created
}

/**
 * Process uploaded files into a directory structure whose file nodes still
 * need their blobs (see {@link updateFileBlobs}).
 */
export function processUploadedFiles(files: UploadedFile[], options?: ProcessUploadedFilesOptions): ProcessedDirectory {
	const { skipNormalization = false } = options || {}
	const treeFiles: Array<SiteTreeFile<BlobRef>> = []
	for (const file of files) {
		// Skip undefined/null files (defensive)
		if (!file?.name) {
			console.error('Skipping undefined or invalid file in processUploadedFiles')
			continue
		}
		// Remove any base folder name from the path (for web uploads)
		// Skip if paths are already relative (CLI use case)
		const path = skipNormalization ? file.name : file.name.replace(/^[^/]*\//, '')
		// Skip files in .git directories
		if (path.startsWith('.git/') || path === '.git') continue
		treeFiles.push({
			path,
			// Will be filled after upload
			node: { $type: 'place.wisp.fs#file', type: 'file', blob: undefined as unknown as BlobRef },
		})
	}
	return { directory: buildSiteDirectory(treeFiles), fileCount: treeFiles.length }
}

export interface UpdateFileBlobsOptions {
	/**
	 * Skip path normalization when matching files.
	 * Use true for CLI where paths are already relative to site directory.
	 */
	skipNormalization?: boolean
}

/**
 * Update file blobs in directory structure after upload
 * Uses path-based matching to correctly match files in nested directories
 * Filters out files that were not successfully uploaded
 */
export function updateFileBlobs(
	directory: Directory,
	uploadResults: FileUploadResult[],
	filePaths: string[],
	currentPath: string = '',
	successfulPaths?: Set<string>,
	options?: UpdateFileBlobsOptions,
): Directory {
	const { skipNormalization = false } = options || {}
	const updatedEntries = directory.entries
		.map((entry) => {
			if ('type' in entry.node && entry.node.type === 'file') {
				// Build the full path for this file
				const fullPath = currentPath ? `${currentPath}/${entry.name}` : entry.name

				// If successfulPaths is provided, skip files that weren't successfully uploaded
				if (successfulPaths && !successfulPaths.has(fullPath)) {
					return null // Filter out failed files
				}

				// Find exact match in filePaths
				const fileIndex = filePaths.findIndex((path) => {
					if (skipNormalization) {
						// Direct match for CLI use case
						return path === fullPath
					}
					// Normalize both paths by removing leading base folder (web upload case)
					const normalizedUploadPath = path.replace(/^[^/]*\//, '')
					const normalizedEntryPath = fullPath
					return normalizedUploadPath === normalizedEntryPath || path === fullPath
				})

				if (fileIndex !== -1 && uploadResults[fileIndex]) {
					const result = uploadResults[fileIndex]
					const blobRef = result.blobRef

					return {
						...entry,
						node: {
							$type: 'place.wisp.fs#file' as const,
							type: 'file' as const,
							blob: blobRef,
							...(result.encoding && { encoding: result.encoding }),
							...(result.mimeType && { mimeType: result.mimeType }),
							base64: result.base64 ?? false,
						},
					}
				} else {
					console.error(`Could not find blob for file: ${fullPath}`)
					return null // Filter out files without blobs
				}
			} else if ('type' in entry.node && entry.node.type === 'directory') {
				const dirPath = currentPath ? `${currentPath}/${entry.name}` : entry.name
				return {
					...entry,
					node: updateFileBlobs(entry.node as Directory, uploadResults, filePaths, dirPath, successfulPaths, options),
				}
			}
			return entry
		})
		.filter((entry) => entry !== null) as Entry[] // Remove null entries (failed files)

	const result = {
		$type: 'place.wisp.fs#directory' as const,
		type: 'directory' as const,
		entries: updatedEntries,
	}

	return result
}

export { countFilesInDirectory } from './subfs-split'

/**
 * Recursively collect file CIDs from entries for incremental update tracking
 */
export function collectFileCidsFromEntries(
	entries: Entry[],
	pathPrefix: string,
	fileCids: Record<string, string>,
): void {
	for (const entry of entries) {
		const currentPath = pathPrefix ? `${pathPrefix}/${entry.name}` : entry.name
		const node = entry.node

		if ('type' in node && node.type === 'directory' && 'entries' in node) {
			collectFileCidsFromEntries(node.entries, currentPath, fileCids)
		} else if ('type' in node && node.type === 'file' && 'blob' in node) {
			const fileNode = node as File
			if (fileNode.blob) {
				const cid = extractBlobCid(fileNode.blob)
				if (cid) {
					fileCids[currentPath] = cid
				} else {
					console.warn(`[collectFileCids] Could not extract CID for file: ${currentPath}`)
				}
			}
		}
	}
}
