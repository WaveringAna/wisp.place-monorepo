import { createHash } from 'node:crypto'
import { gzipSync } from 'node:zlib'
import { expandSubfs, extractBlobCid } from '@wispplace/atproto-utils'
import type { FsDirectory } from '@wispplace/fs-utils/site-tree'
import type { SiteFile } from './files'
import type { SiteCodec } from './ports'
import { MemoryRepo } from './testing'

/** The server's codec, inlined so library tests do not depend on main-app. */
export const nodeCodec: SiteCodec = {
	gzip: async (bytes) => gzipSync(bytes, { level: 9 }),
	sha256: async (bytes) => createHash('sha256').update(bytes).digest(),
}

const encoder = new TextEncoder()

/** A SiteFile over in-memory bytes; `reads` counts body reads. */
export function siteFile(path: string, body: string | Uint8Array, mimeType = 'text/plain') {
	const bytes = typeof body === 'string' ? encoder.encode(body) : body
	const file: SiteFile & { reads: number } = {
		path,
		size: bytes.byteLength,
		mimeType,
		reads: 0,
		source: {
			arrayBuffer: async () => {
				file.reads++
				return bytes.slice().buffer
			},
			text: async () => new TextDecoder().decode(bytes),
		},
	}
	return file
}

/** A DOM-like File candidate for prepareSiteFiles. */
export function candidate(name: string, body = 'x', type = 'text/plain', webkitRelativePath?: string): File {
	const file = new File([body], name, { type })
	if (webkitRelativePath !== undefined) Object.defineProperty(file, 'webkitRelativePath', { value: webkitRelativePath })
	return file
}

export function newRepo(name = 'alice'): MemoryRepo {
	return new MemoryRepo(`did:plc:${name}${crypto.randomUUID().replaceAll('-', '').slice(0, 12)}`)
}

/** Expand a site's root the way hosting does and list every file path with its blob CID. */
export async function servedFiles(repo: MemoryRepo, siteName: string): Promise<Map<string, string>> {
	const record = repo.value('place.wisp.fs', siteName)
	const expanded = await expandSubfs(record.root, {
		rootOwnerDid: repo.did,
		fetchSubfsRecord: async (subject) => {
			const owner = subject.repo === repo.did ? repo : undefined
			return owner?.value('place.wisp.subfs', subject.rkey) ?? null
		},
	})
	const files = new Map<string, string>()
	const walk = (directory: FsDirectory<unknown>, prefix: string) => {
		for (const entry of directory.entries) {
			const path = prefix ? `${prefix}/${entry.name}` : entry.name
			if (!('type' in entry.node)) continue
			if (entry.node.type === 'file') files.set(path, extractBlobCid(entry.node.blob) ?? '')
			if (entry.node.type === 'directory') walk(entry.node, path)
		}
	}
	walk(expanded.root as unknown as FsDirectory<unknown>, '')
	return files
}
