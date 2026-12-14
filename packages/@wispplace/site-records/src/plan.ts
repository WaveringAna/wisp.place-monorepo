import type { FsDirectory, FsDirectoryNode, FsEntry, SubfsRecord } from '@wispplace/fs-utils/site-tree'
import {
	countFilesInDirectory,
	estimateDirectorySize,
	findLargeDirectories,
	findSplittableDirectory,
	type LargeDirectory,
	replaceDirectoryWithSubfs,
	splitDirectoryIntoChunks,
} from '@wispplace/fs-utils/subfs-split'
import { toSubfsDirectory } from '@wispplace/fs-utils/types'
import { failed } from './errors'
import { createManifest, SUBFS_COLLECTION } from './records'

/**
 * Size budget for one record. The PDS refuses records over its limit (150 KB on
 * the reference PDS), and the JSON length is only an estimate of the encoded
 * record, so both ceilings keep headroom.
 */
export const MAX_MANIFEST_SIZE = 140 * 1024
export const MAX_SUBFS_SIZE = 75 * 1024
/** Chunks aim below the SubFS ceiling so the record envelope still fits. */
export const SUBFS_CHUNK_TARGET_SIZE = MAX_SUBFS_SIZE - 2 * 1024
/** Files the root manifest keeps inline before directories are moved out. */
export const INLINE_FILE_COUNT_TARGET = 200
/** Root files moved into one SubFS record when no directory is left to move. */
export const ROOT_FILE_BATCH_SIZE = 100
const MAX_SPLIT_ATTEMPTS = 100

/** Writes one SubFS record and returns its `at://` subject. */
export type WriteSubfs<Blob> = (record: SubfsRecord<Blob>) => Promise<string>

interface PlanState<Blob> {
	directory: FsDirectory<Blob>
	inlineFileCount: number
}

function needsSplit<Blob>(siteName: string, state: PlanState<Blob>, totalFileCount: number): boolean {
	return (
		state.inlineFileCount > INLINE_FILE_COUNT_TARGET ||
		JSON.stringify(createManifest(siteName, state.directory, totalFileCount)).length > MAX_MANIFEST_SIZE
	)
}

function subfsRecord<Blob>(root: FsDirectory<Blob>, fileCount: number): SubfsRecord<Blob> {
	return { $type: SUBFS_COLLECTION, root: toSubfsDirectory(root), fileCount, createdAt: new Date().toISOString() }
}

function flatSubfsEntry<Blob>(name: string, subject: string): FsEntry<Blob> {
	return { name, node: { $type: 'place.wisp.fs#subfs', type: 'subfs', subject, flat: true } }
}

/**
 * `directory` with every `flat: false` SubFS reference turned into a folder of
 * the same name holding one flat reference to the same record. The two mean
 * the same tree, but only the flat form survives the move into a
 * `place.wisp.subfs` record, whose references always splice. Flat references
 * (earlier chunks) move as they are. Unchanged when it holds no reference, so
 * plain directories are written exactly as before.
 */
function spliceable<Blob>(directory: FsDirectory<Blob>): FsDirectory<Blob> {
	let changed = false
	const entries = directory.entries.map((entry): FsEntry<Blob> => {
		const node = entry.node
		if (!('type' in node)) return entry
		if (node.type === 'subfs' && node.flat === false) {
			changed = true
			const folder: FsDirectoryNode<Blob> = {
				$type: 'place.wisp.fs#directory',
				type: 'directory',
				entries: [flatSubfsEntry('__subfs_0', node.subject)],
			}
			return { ...entry, node: folder }
		}
		if (node.type === 'directory') {
			const inner = spliceable(node)
			if (inner === node) return entry
			changed = true
			return { ...entry, node: { ...inner, $type: 'place.wisp.fs#directory' } }
		}
		return entry
	})
	return changed ? { ...directory, entries } : directory
}

function replaceEntriesAt<Blob>(
	directory: FsDirectory<Blob>,
	path: readonly string[],
	entries: FsEntry<Blob>[],
): FsDirectory<Blob> {
	if (path.length === 0) return { ...directory, entries }
	const [head, ...tail] = path
	return {
		...directory,
		entries: directory.entries.map((entry): FsEntry<Blob> => {
			if (entry.name !== head || !('type' in entry.node) || entry.node.type !== 'directory') return entry
			const node: FsDirectoryNode<Blob> = {
				...replaceEntriesAt(entry.node, tail, entries),
				$type: 'place.wisp.fs#directory',
			}
			return { ...entry, node }
		}),
	}
}

function largestSplittable<Blob>(directory: FsDirectory<Blob>): LargeDirectory<Blob> | null {
	const largest = findLargeDirectories(directory).sort((left, right) => right.size - left.size)[0]
	return largest ? findSplittableDirectory(largest, SUBFS_CHUNK_TARGET_SIZE) : null
}

/**
 * Move a directory out: whole into one record (`flat: false`, keeping its
 * name) when it fits, else its entries chunked across records spliced back
 * in place as flat `__subfs_<split>_<chunk>` entries.
 */
async function moveDirectory<Blob>(
	state: PlanState<Blob>,
	target: LargeDirectory<Blob>,
	writeSubfs: WriteSubfs<Blob>,
	splitId: number,
): Promise<PlanState<Blob>> {
	// A directory moved earlier in this plan may already hold references to
	// records written for its children; they become nested references.
	const moved = spliceable(target.directory)
	const inlineFileCount = state.inlineFileCount - target.fileCount
	if (target.size <= MAX_SUBFS_SIZE) {
		const subject = await writeSubfs(subfsRecord(moved, target.fileCount))
		return { directory: replaceDirectoryWithSubfs(state.directory, target.path, subject), inlineFileCount }
	}
	const chunks = splitDirectoryIntoChunks(moved, SUBFS_CHUNK_TARGET_SIZE)
	if (chunks.length < 2 || chunks.some((chunk) => estimateDirectorySize(chunk) > MAX_SUBFS_SIZE)) {
		throw failed('plan_manifest')
	}
	const entries: FsEntry<Blob>[] = []
	for (const [index, chunk] of chunks.entries()) {
		const subject = await writeSubfs(subfsRecord(chunk, countFilesInDirectory(chunk)))
		entries.push(flatSubfsEntry(`__subfs_${splitId}_${index}`, subject))
	}
	return { directory: replaceEntriesAt(state.directory, target.path.split('/'), entries), inlineFileCount }
}

/** With no directory left to move, move the first root files into one flat record. */
async function moveRootFiles<Blob>(
	state: PlanState<Blob>,
	writeSubfs: WriteSubfs<Blob>,
	splitId: number,
): Promise<PlanState<Blob>> {
	const rootFiles = state.directory.entries.filter((entry) => 'type' in entry.node && entry.node.type === 'file')
	if (rootFiles.length === 0) throw failed('plan_manifest')
	const batch = rootFiles.slice(0, ROOT_FILE_BATCH_SIZE)
	const subject = await writeSubfs(
		subfsRecord({ $type: 'place.wisp.fs#directory', type: 'directory', entries: batch }, batch.length),
	)
	const remaining = state.directory.entries.filter((entry) => !batch.includes(entry))
	return {
		directory: { ...state.directory, entries: [...remaining, flatSubfsEntry(`__subfs_${splitId}_0`, subject)] },
		inlineFileCount: state.inlineFileCount - batch.length,
	}
}

/**
 * Shrink a site tree until its root manifest fits, writing SubFS records as it
 * goes. Each round moves the largest directory (descending into an oversized
 * child first, see `findSplittableDirectory`), or a batch of root files when
 * no directory is left. Returns the root to commit. Throws `failed` when it
 * cannot fit; the records already written are the caller's to clean up.
 */
export async function planManifest<Blob>(
	siteName: string,
	root: FsDirectory<Blob>,
	totalFileCount: number,
	writeSubfs: WriteSubfs<Blob>,
): Promise<FsDirectory<Blob>> {
	let state: PlanState<Blob> = { directory: root, inlineFileCount: totalFileCount }
	for (let attempt = 1; attempt <= MAX_SPLIT_ATTEMPTS && needsSplit(siteName, state, totalFileCount); attempt++) {
		const target = largestSplittable(state.directory)
		state = target
			? await moveDirectory(state, target, writeSubfs, attempt)
			: await moveRootFiles(state, writeSubfs, attempt)
	}
	if (needsSplit(siteName, state, totalFileCount)) throw failed('plan_manifest')
	return state.directory
}
