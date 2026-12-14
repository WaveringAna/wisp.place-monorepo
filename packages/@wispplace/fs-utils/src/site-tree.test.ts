import { describe, expect, test } from 'bun:test'
import type { Entry } from '@wispplace/lexicons/types/place/wisp/fs'
import {
	buildSiteDirectory,
	type ProcessedDirectory,
	type ProcessUploadedFilesOptions,
	processUploadedFiles,
	type UploadedFile,
} from './tree'

/**
 * The tree builder before buildSiteDirectory replaced it, kept verbatim as the
 * oracle: entry order is part of every manifest written, so the new builder
 * must produce the same order for every valid input.
 */
// biome-ignore-start lint: frozen copy of the previous implementation
function previousProcessUploadedFiles(
	files: UploadedFile[],
	options?: ProcessUploadedFilesOptions,
): ProcessedDirectory {
	const { skipNormalization = false } = options || {}
	const entries: Entry[] = []
	let fileCount = 0

	// Group files by directory
	const directoryMap = new Map<string, UploadedFile[]>()

	for (const file of files) {
		// Skip undefined/null files (defensive)
		if (!file?.name) {
			console.error('Skipping undefined or invalid file in processUploadedFiles')
			continue
		}

		// Remove any base folder name from the path (for web uploads)
		// Skip if paths are already relative (CLI use case)
		const normalizedPath = skipNormalization ? file.name : file.name.replace(/^[^/]*\//, '')

		// Skip files in .git directories
		if (normalizedPath.startsWith('.git/') || normalizedPath === '.git') {
			continue
		}

		const parts = normalizedPath.split('/')

		if (parts.length === 1) {
			// Root level file
			entries.push({
				name: parts[0]!,
				node: {
					$type: 'place.wisp.fs#file' as const,
					type: 'file' as const,
					blob: undefined as any, // Will be filled after upload
				},
			})
			fileCount++
		} else {
			// File in subdirectory
			const dirPath = parts.slice(0, -1).join('/')
			if (!directoryMap.has(dirPath)) {
				directoryMap.set(dirPath, [])
			}
			directoryMap.get(dirPath)!.push({
				...file,
				name: normalizedPath,
			})
		}
	}

	// Process subdirectories
	for (const [dirPath, dirFiles] of directoryMap) {
		const dirEntries: Entry[] = []

		for (const file of dirFiles) {
			const fileName = file.name.split('/').pop()!
			dirEntries.push({
				name: fileName,
				node: {
					$type: 'place.wisp.fs#file' as const,
					type: 'file' as const,
					blob: undefined as any, // Will be filled after upload
				},
			})
			fileCount++
		}

		// Build nested directory structure
		const pathParts = dirPath.split('/')
		let currentEntries = entries

		for (let i = 0; i < pathParts.length; i++) {
			const part = pathParts[i]
			const isLast = i === pathParts.length - 1

			let existingEntry = currentEntries.find((e) => e.name === part)

			if (!existingEntry) {
				const newDir = {
					$type: 'place.wisp.fs#directory' as const,
					type: 'directory' as const,
					entries: isLast ? dirEntries : [],
				}

				existingEntry = {
					name: part!,
					node: newDir,
				}
				currentEntries.push(existingEntry)
			} else if ('entries' in existingEntry.node && isLast) {
				;(existingEntry.node as any).entries.push(...dirEntries)
			}

			if (existingEntry && 'entries' in existingEntry.node) {
				currentEntries = (existingEntry.node as any).entries
			}
		}
	}

	const result = {
		directory: {
			$type: 'place.wisp.fs#directory' as const,
			type: 'directory' as const,
			entries,
		},
		fileCount,
	}

	return result
}
// biome-ignore-end lint: frozen copy of the previous implementation

const SEGMENTS = ['a', 'b', 'c', 'index.html', 'x.css', 'deep']

function randomPaths(seed: number): string[] {
	let state = seed
	// mulberry32
	const next = (limit: number) => {
		state = (state + 0x6d2b79f5) | 0
		let value = Math.imul(state ^ (state >>> 15), 1 | state)
		value = (value + Math.imul(value ^ (value >>> 7), 61 | value)) ^ value
		return ((value ^ (value >>> 14)) >>> 0) % limit
	}
	const paths = new Set<string>()
	const count = 1 + next(40)
	for (let attempt = 0; paths.size < count && attempt < 1000; attempt++) {
		const depth = 1 + next(4)
		const parts = Array.from({ length: depth }, () => SEGMENTS[next(SEGMENTS.length)]!)
		parts[depth - 1] = `${parts[depth - 1]}-${next(5)}.f`
		paths.add(parts.join('/'))
	}
	// Valid inputs never use a file path as a folder.
	return [...paths].filter((path) => ![...paths].some((other) => other.startsWith(`${path}/`)))
}

const upload = (name: string): UploadedFile => ({ name, content: Buffer.alloc(0), mimeType: 'text/plain', size: 0 })

describe('buildSiteDirectory', () => {
	test('orders entries exactly as the previous builder did, for 2000 random sites', () => {
		for (let seed = 1; seed <= 2000; seed++) {
			const paths = randomPaths(seed)
			const previous = previousProcessUploadedFiles(paths.map(upload), { skipNormalization: true })
			expect(processUploadedFiles(paths.map(upload), { skipNormalization: true })).toEqual(previous)
		}
	})

	test('puts root files first, then each folder with all of its files when it first holds one', () => {
		const node = { $type: 'place.wisp.fs#file' as const, type: 'file' as const, blob: 'b' }
		const names = (entries: Entry[] | { name: string }[]) => entries.map((entry) => entry.name)
		const tree = buildSiteDirectory(['a/x', 'index.html', 'a/b/y', 'a/z', 'c/w'].map((path) => ({ path, node })))
		expect(names(tree.entries)).toEqual(['index.html', 'a', 'c'])
		const a = tree.entries[1]!.node as { entries: { name: string }[] }
		expect(names(a.entries)).toEqual(['x', 'z', 'b'])
	})

	test('rejects a duplicate path and a file used as a folder', () => {
		const node = { $type: 'place.wisp.fs#file' as const, type: 'file' as const, blob: 'b' }
		expect(() =>
			buildSiteDirectory([
				{ path: 'a', node },
				{ path: 'a', node },
			]),
		).toThrow()
		expect(() =>
			buildSiteDirectory([
				{ path: 'a', node },
				{ path: 'a/b', node },
			]),
		).toThrow()
	})
})
