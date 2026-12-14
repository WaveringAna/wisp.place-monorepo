/**
 * The `place.wisp.fs` and `place.wisp.subfs` tree shapes, generic over how a
 * blob ref is represented. With `Blob = BlobRef` they are structurally the
 * generated lexicon types (`Directory`, `Entry`, ...), so lexicon values pass
 * in and out without casts; with the plain JSON blob form they describe what a
 * browser client reads and writes. No runtime dependencies, so browser bundles
 * can import it.
 */

/** The plain JSON form of a blob ref, as a browser client sees it. */
export interface JsonBlobRef {
	$type: 'blob'
	ref: { $link: string }
	mimeType: string
	size: number
}

/** A node of an unknown future type, kept as-is. */
export interface UnknownNode {
	$type: string
}

export interface FsFileNode<Blob> {
	$type: 'place.wisp.fs#file'
	type: 'file'
	blob: Blob
	encoding?: 'gzip'
	mimeType?: string
	base64?: boolean
}

export interface FsSubfsNode {
	$type: 'place.wisp.fs#subfs'
	type: 'subfs'
	subject: string
	flat?: boolean
}

export interface FsDirectory<Blob> {
	$type?: 'place.wisp.fs#directory'
	type: 'directory'
	entries: FsEntry<Blob>[]
}

export type FsDirectoryNode<Blob> = FsDirectory<Blob> & { $type: 'place.wisp.fs#directory' }

export interface FsEntry<Blob> {
	$type?: 'place.wisp.fs#entry'
	name: string
	node: FsFileNode<Blob> | FsDirectoryNode<Blob> | FsSubfsNode | UnknownNode
}

export interface FsRecord<Blob> {
	$type: 'place.wisp.fs'
	site: string
	root: FsDirectory<Blob>
	fileCount?: number
	createdAt: string
	[k: string]: unknown
}

export interface SubfsFileNode<Blob> {
	$type: 'place.wisp.subfs#file'
	type: 'file'
	blob: Blob
	encoding?: 'gzip'
	mimeType?: string
	base64?: boolean
}

export interface SubfsSubfsNode {
	$type: 'place.wisp.subfs#subfs'
	type: 'subfs'
	subject: string
}

export interface SubfsDirectory<Blob> {
	$type?: 'place.wisp.subfs#directory'
	type: 'directory'
	entries: SubfsEntry<Blob>[]
}

export type SubfsDirectoryNode<Blob> = SubfsDirectory<Blob> & { $type: 'place.wisp.subfs#directory' }

export interface SubfsEntry<Blob> {
	$type?: 'place.wisp.subfs#entry'
	name: string
	node: SubfsFileNode<Blob> | SubfsDirectoryNode<Blob> | SubfsSubfsNode | UnknownNode
}

export interface SubfsRecord<Blob> {
	$type: 'place.wisp.subfs'
	root: SubfsDirectory<Blob>
	fileCount?: number
	createdAt: string
	[k: string]: unknown
}

/** Either lexicon's directory: what tree walkers that only read structure accept. */
export type AnyDirectory<Blob> = FsDirectory<Blob> | SubfsDirectory<Blob>
export type AnyEntry<Blob> = FsEntry<Blob> | SubfsEntry<Blob>
export type AnyFileNode<Blob> = FsFileNode<Blob> | SubfsFileNode<Blob>

export function isFileNode<Blob>(node: AnyEntry<Blob>['node']): node is AnyFileNode<Blob> {
	return 'type' in node && node.type === 'file'
}

export function isDirectoryNode<Blob>(node: FsEntry<Blob>['node']): node is FsDirectoryNode<Blob>
export function isDirectoryNode<Blob>(node: SubfsEntry<Blob>['node']): node is SubfsDirectoryNode<Blob>
export function isDirectoryNode<Blob>(node: AnyEntry<Blob>['node']): boolean {
	return 'type' in node && node.type === 'directory'
}

export function isSubfsNode(node: AnyEntry<unknown>['node']): node is FsSubfsNode | SubfsSubfsNode {
	return 'type' in node && node.type === 'subfs'
}
