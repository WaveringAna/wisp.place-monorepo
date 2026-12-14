import type {
	FsDirectory,
	FsEntry,
	SubfsDirectory,
	SubfsDirectoryNode,
	SubfsEntry,
	SubfsFileNode,
	SubfsSubfsNode,
} from './site-tree'

function toTypedSubfsDirectory<Blob>(directory: FsDirectory<Blob>): SubfsDirectoryNode<Blob> {
	return {
		...toSubfsDirectory(directory),
		$type: 'place.wisp.subfs#directory',
	}
}

/**
 * Convert a `place.wisp.fs` directory to the `place.wisp.subfs` lexicon: every
 * `$type` is renamed to the subfs namespace, and subfs references lose `flat`
 * (nested subfs references always splice). A directory or entry without a
 * `$type` stays without one.
 */
export function toSubfsDirectory<Blob>(directory: FsDirectory<Blob>): SubfsDirectory<Blob> {
	return {
		...(directory.$type && { $type: 'place.wisp.subfs#directory' as const }),
		type: 'directory',
		entries: directory.entries.map(toSubfsEntry),
	}
}

function toSubfsEntry<Blob>(entry: FsEntry<Blob>): SubfsEntry<Blob> {
	return {
		...(entry.$type && { $type: 'place.wisp.subfs#entry' as const }),
		name: entry.name,
		node: toSubfsNode(entry.node),
	}
}

function toSubfsNode<Blob>(node: FsEntry<Blob>['node']): SubfsEntry<Blob>['node'] {
	if (!('type' in node)) return node
	if (node.type === 'directory') return toTypedSubfsDirectory(node)
	if (node.type === 'file') {
		const file: SubfsFileNode<Blob> = {
			$type: 'place.wisp.subfs#file',
			type: 'file',
			blob: node.blob,
			encoding: node.encoding,
			mimeType: node.mimeType,
			base64: node.base64,
		}
		return file
	}
	const subfs: SubfsSubfsNode = { $type: 'place.wisp.subfs#subfs', type: 'subfs', subject: node.subject }
	return subfs
}
