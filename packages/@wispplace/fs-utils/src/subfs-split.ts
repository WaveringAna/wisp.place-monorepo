import type { FsDirectory, FsDirectoryNode, FsEntry } from './site-tree'

/**
 * Pure helpers for splitting a large site tree into `place.wisp.subfs` records.
 * Generic over the blob representation: nothing here reads a blob ref.
 */

/**
 * Estimate the JSON size of a directory tree
 */
export function estimateDirectorySize(directory: FsDirectory<unknown>): number {
	return JSON.stringify(directory).length
}

/**
 * Count files in a directory tree
 */
export function countFilesInDirectory(directory: FsDirectory<unknown>): number {
	let count = 0
	for (const entry of directory.entries) {
		if ('type' in entry.node && entry.node.type === 'file') {
			count++
		} else if ('type' in entry.node && entry.node.type === 'directory') {
			count += countFilesInDirectory(entry.node)
		}
	}
	return count
}

export interface LargeDirectory<Blob = unknown> {
	path: string
	directory: FsDirectory<Blob>
	size: number
	fileCount: number
}

function describeDirectory<Blob>(path: string, directory: FsDirectory<Blob>): LargeDirectory<Blob> {
	return { path, directory, size: estimateDirectorySize(directory), fileCount: countFilesInDirectory(directory) }
}

function childDirectories<Blob>(target: LargeDirectory<Blob>): LargeDirectory<Blob>[] {
	return target.directory.entries.flatMap((entry) =>
		'type' in entry.node && entry.node.type === 'directory'
			? [describeDirectory(`${target.path}/${entry.name}`, entry.node)]
			: [],
	)
}

/**
 * Find all directories in a tree with their paths and sizes
 */
export function findLargeDirectories<Blob>(
	directory: FsDirectory<Blob>,
	currentPath: string = '',
): LargeDirectory<Blob>[] {
	const result: LargeDirectory<Blob>[] = []

	for (const entry of directory.entries) {
		if ('type' in entry.node && entry.node.type === 'directory') {
			const dirPath = currentPath ? `${currentPath}/${entry.name}` : entry.name
			result.push(describeDirectory(dirPath, entry.node))
			result.push(...findLargeDirectories(entry.node, dirPath))
		}
	}

	return result
}

/**
 * The directory to move out into subfs records when `target` is chosen: the
 * target itself, or its largest subdirectory (recursively) when that one is
 * too big for a single record. Chunking only divides a directory's own
 * entries, so an oversized child would otherwise land whole in one chunk,
 * over `maxSize` and the lexicon's 500-entry limit.
 */
export function findSplittableDirectory<Blob>(target: LargeDirectory<Blob>, maxSize: number): LargeDirectory<Blob> {
	const largestChild = childDirectories(target).reduce<LargeDirectory<Blob> | null>(
		(largest, child) => (!largest || child.size > largest.size ? child : largest),
		null,
	)
	return largestChild && largestChild.size > maxSize ? findSplittableDirectory(largestChild, maxSize) : target
}

/**
 * Replace a directory with a subfs node in the tree
 */
export function replaceDirectoryWithSubfs<Blob>(
	directory: FsDirectory<Blob>,
	targetPath: string,
	subfsUri: string,
): FsDirectoryNode<Blob> {
	const pathParts = targetPath.split('/')
	const targetName = pathParts[pathParts.length - 1]

	// If this is a root-level directory
	if (pathParts.length === 1) {
		const newEntries = directory.entries.map((entry): FsEntry<Blob> => {
			if (entry.name === targetName && 'type' in entry.node && entry.node.type === 'directory') {
				return {
					name: entry.name,
					node: {
						$type: 'place.wisp.fs#subfs',
						type: 'subfs',
						subject: subfsUri,
						flat: false, // Preserve directory structure
					},
				}
			}
			return entry
		})

		return { $type: 'place.wisp.fs#directory', type: 'directory', entries: newEntries }
	}

	// Recursively navigate to parent directory. Match the whole first
	// segment: a prefix match would also descend into `a` for `assets/...`.
	const newEntries = directory.entries.map((entry): FsEntry<Blob> => {
		if ('type' in entry.node && entry.node.type === 'directory' && entry.name === pathParts[0]) {
			return {
				name: entry.name,
				node: replaceDirectoryWithSubfs(entry.node, pathParts.slice(1).join('/'), subfsUri),
			}
		}
		return entry
	})

	return { $type: 'place.wisp.fs#directory', type: 'directory', entries: newEntries }
}

/**
 * Split a large directory into multiple smaller chunks that each fit within maxSize
 * Used when a single directory is too large for one subfs record
 */
export function splitDirectoryIntoChunks<Blob>(directory: FsDirectory<Blob>, maxSize: number): FsDirectoryNode<Blob>[] {
	const chunk = (entries: FsEntry<Blob>[]): FsDirectoryNode<Blob> => ({
		$type: 'place.wisp.fs#directory',
		type: 'directory',
		entries,
	})
	const emptySize = estimateDirectorySize(chunk([]))
	const chunks: FsDirectoryNode<Blob>[] = []
	let currentChunkEntries: FsEntry<Blob>[] = []
	let currentChunkSize = emptySize

	for (const entry of directory.entries) {
		// The entry plus a separating comma
		const entrySize = JSON.stringify(entry).length + 1

		// If adding this entry would exceed max size, start a new chunk
		if (currentChunkEntries.length > 0 && currentChunkSize + entrySize > maxSize) {
			chunks.push(chunk(currentChunkEntries))
			currentChunkEntries = []
			currentChunkSize = emptySize
		}

		currentChunkEntries.push(entry)
		currentChunkSize += entrySize
	}

	// Add the last chunk if it has entries
	if (currentChunkEntries.length > 0) chunks.push(chunk(currentChunkEntries))

	return chunks
}
