import { describe, expect, test } from 'bun:test'
import { type CopyProgress, copySite } from './copy'
import { deploySite } from './deploy'
import type { SiteFile } from './files'
import { RepoError } from './ports'
import { newRepo, nodeCodec, servedFiles, siteFile } from './test-support'
import type { MemoryRepo } from './testing'

const SITE = 'site'

async function deploy(repo: MemoryRepo, files: readonly SiteFile[], siteName = SITE) {
	return await deploySite({ repo, codec: nodeCodec, siteName, files })
}

function manyFiles(count: number, directory: string, name = (index: number) => `${index}-${'x'.repeat(80)}.svg`) {
	return Array.from({ length: count }, (_, index) =>
		siteFile(`${directory}/${name(index)}`, `<svg>${directory}${index}</svg>`, 'image/svg+xml'),
	)
}

async function blobRef(repo: MemoryRepo, body: string, mimeType = 'text/plain') {
	return (await repo.uploadBlob(new TextEncoder().encode(body), mimeType)).blob
}

/**
 * A site laid out the way the CLI writes deep trees: a root SubFS reference
 * (flat: false) to a record that references a nested record, a second
 * reference to that same nested record, and one subject in someone else's repo.
 */
async function nestedSite(source: MemoryRepo, external: MemoryRepo) {
	const file = async (name: string, body: string) => ({
		name,
		node: { $type: 'place.wisp.subfs#file', type: 'file', blob: await blobRef(source, body), base64: false },
	})
	await source.putRecord('place.wisp.subfs', 'chunk', {
		$type: 'place.wisp.subfs',
		root: { $type: 'place.wisp.subfs#directory', type: 'directory', entries: [await file('deep.txt', 'deep')] },
		fileCount: 1,
		createdAt: '2026-01-01T00:00:00.000Z',
	})
	await source.putRecord('place.wisp.subfs', 'parent', {
		$type: 'place.wisp.subfs',
		root: {
			$type: 'place.wisp.subfs#directory',
			type: 'directory',
			entries: [
				await file('shallow.txt', 'shallow'),
				{
					name: 'more',
					node: {
						$type: 'place.wisp.subfs#subfs',
						type: 'subfs',
						subject: `at://${source.did}/place.wisp.subfs/chunk`,
					},
				},
			],
		},
		fileCount: 2,
		createdAt: '2026-01-01T00:00:00.000Z',
	})
	const shared = await external.uploadBlob(new TextEncoder().encode('theirs'), 'text/plain')
	await external.putRecord('place.wisp.subfs', 'theirs', {
		$type: 'place.wisp.subfs',
		root: {
			type: 'directory',
			entries: [{ name: 'theirs.txt', node: { $type: 'place.wisp.subfs#file', type: 'file', blob: shared.blob } }],
		},
		createdAt: '2026-01-01T00:00:00.000Z',
	})
	await source.putRecord('place.wisp.fs', SITE, {
		$type: 'place.wisp.fs',
		site: SITE,
		root: {
			$type: 'place.wisp.fs#directory',
			type: 'directory',
			entries: [
				{
					name: 'index.html',
					node: {
						$type: 'place.wisp.fs#file',
						type: 'file',
						blob: await blobRef(source, '<p>i</p>', 'application/octet-stream'),
						encoding: 'gzip',
						mimeType: 'text/html',
						base64: false,
					},
				},
				{
					name: 'assets',
					node: {
						$type: 'place.wisp.fs#subfs',
						type: 'subfs',
						subject: `at://${source.did}/place.wisp.subfs/parent`,
						flat: false,
					},
				},
				{
					name: 'again',
					node: {
						$type: 'place.wisp.fs#subfs',
						type: 'subfs',
						subject: `at://${source.did}/place.wisp.subfs/chunk`,
						flat: false,
					},
				},
				{
					name: 'ext',
					node: {
						$type: 'place.wisp.fs#subfs',
						type: 'subfs',
						subject: `at://${external.did}/place.wisp.subfs/theirs`,
						flat: false,
					},
				},
			],
		},
		fileCount: 5,
		createdAt: '2026-01-01T00:00:00.000Z',
	})
	await source.putRecord('place.wisp.settings', SITE, {
		$type: 'place.wisp.settings',
		directoryListing: false,
		cleanUrls: true,
	})
}

function sourceWrites(source: MemoryRepo, before: number) {
	return source.calls.slice(before).filter((call) => call.op !== 'getRecord' && call.op !== 'getBlob')
}

describe('copySite', () => {
	test('copies a split site: same blobs and files, new SubFS records in the destination, source untouched', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		await deploy(source, [
			siteFile('index.html', '<p>hi</p>', 'text/html'),
			...manyFiles(600, 'icons'),
			...manyFiles(150, 'docs'),
		])
		const before = source.calls.length
		const sourceRecords = JSON.stringify([...source.records])

		const events: CopyProgress[] = []
		const result = await copySite({
			source,
			destination,
			siteName: SITE,
			ifExists: 'refuse',
			onProgress: (event) => events.push(event),
		})

		expect(sourceWrites(source, before)).toEqual([])
		expect(JSON.stringify([...source.records])).toBe(sourceRecords)
		expect([...(await servedFiles(destination, SITE))].sort()).toEqual([...(await servedFiles(source, SITE))].sort())
		expect(result).toMatchObject({
			blobsCopied: 751,
			blobsReused: 0,
			subfsWritten: source.rkeys('place.wisp.subfs').length,
		})
		for (const [cid, blob] of destination.blobs) expect(blob.mimeType).toBe(source.blobs.get(cid)!.mimeType)
		const text = JSON.stringify([...destination.records.values()])
		expect(text).not.toContain(source.did)
		expect(destination.rkeys('place.wisp.subfs').some((rkey) => source.rkeys('place.wisp.subfs').includes(rkey))).toBe(
			false,
		)
		expect(events.filter((event) => event.type === 'blob' && event.status === 'copied')).toHaveLength(751)
	})

	test('rewrites nested and shared SubFS subjects, writes children first, keeps external subjects and copies settings', async () => {
		const source = newRepo('alice')
		const external = newRepo('carol')
		const destination = newRepo('bob')
		await nestedSite(source, external)

		const result = await copySite({ source, destination, siteName: SITE, targetSiteName: 'moved', ifExists: 'refuse' })
		expect(result).toMatchObject({ subfsWritten: 2, settingsCopied: true, blobsCopied: 3 })

		const writes = destination.callsOf('putRecord')
		expect(writes.map((call) => call.collection)).toEqual([
			'place.wisp.subfs',
			'place.wisp.subfs',
			'place.wisp.fs',
			'place.wisp.settings',
		])
		const [child, parent] = writes
		expect(JSON.stringify(parent!.record)).toContain(`at://${destination.did}/place.wisp.subfs/${child!.rkey}`)
		const root = destination.value('place.wisp.fs', 'moved')
		expect(root).toMatchObject({ $type: 'place.wisp.fs', site: 'moved', fileCount: 5 })
		const subjects = root.root.entries
			.filter((entry: any) => entry.node.type === 'subfs')
			.map((entry: any) => entry.node.subject)
		expect(subjects).toEqual([
			`at://${destination.did}/place.wisp.subfs/${parent!.rkey}`,
			`at://${destination.did}/place.wisp.subfs/${child!.rkey}`,
			`at://${external.did}/place.wisp.subfs/theirs`,
		])
		expect(root.root.entries[0].node).toMatchObject({ encoding: 'gzip', mimeType: 'text/html', base64: false })
		expect(destination.value('place.wisp.settings', 'moved')).toEqual({
			$type: 'place.wisp.settings',
			directoryListing: false,
			cleanUrls: true,
		})
		expect(destination.value('place.wisp.subfs', parent!.rkey)).toMatchObject({
			fileCount: 2,
			createdAt: '2026-01-01T00:00:00.000Z',
		})
	})

	test('refuses an existing destination site before writing anything', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		await deploy(source, [siteFile('a.txt', 'a')])
		await deploy(destination, [siteFile('b.txt', 'b')])
		const before = destination.calls.length
		await expect(copySite({ source, destination, siteName: SITE, ifExists: 'refuse' })).rejects.toMatchObject({
			kind: 'conflict',
		})
		expect(destination.calls.slice(before).filter((call) => call.op !== 'getRecord')).toEqual([])
	})

	test('replace reuses blobs the destination site already has and deletes its detached SubFS records', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		const files = [...manyFiles(300, 'icons'), siteFile('index.html', 'new', 'text/html')]
		await deploy(source, files)
		await deploy(destination, [...manyFiles(300, 'icons'), siteFile('index.html', 'old', 'text/html')])
		const oldSubfs = destination.rkeys('place.wisp.subfs')

		const result = await copySite({ source, destination, siteName: SITE, ifExists: 'replace' })
		expect(result).toMatchObject({ blobsReused: 300, blobsCopied: 1, detachedSubfsDeleted: oldSubfs.length })
		expect(destination.rkeys('place.wisp.subfs').some((rkey) => oldSubfs.includes(rkey))).toBe(false)
		expect([...(await servedFiles(destination, SITE))].sort()).toEqual([...(await servedFiles(source, SITE))].sort())
	})

	test('a failed copy removes the SubFS records it wrote, and running it again with replace finishes it', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		await deploy(source, manyFiles(600, 'icons'))
		let failRoot = true
		destination.intercept = (call) => {
			if (failRoot && call.op === 'putRecord' && call.collection === 'place.wisp.fs')
				throw new RepoError({ status: 502 })
		}
		await expect(copySite({ source, destination, siteName: SITE, ifExists: 'refuse' })).rejects.toMatchObject({
			kind: 'failed',
			step: 'commit',
		})
		expect(destination.rkeys('place.wisp.subfs')).toEqual([])
		expect(destination.rkeys('place.wisp.fs')).toEqual([])

		failRoot = false
		await copySite({ source, destination, siteName: SITE, ifExists: 'replace' })
		expect([...(await servedFiles(destination, SITE))].sort()).toEqual([...(await servedFiles(source, SITE))].sort())
	})

	test('fails when the destination returns a different CID for a blob', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		await deploy(source, [siteFile('a.txt', 'a')])
		const upload = destination.uploadBlob.bind(destination)
		destination.uploadBlob = async (bytes, mimeType, options) => ({
			...(await upload(bytes, mimeType, options)),
			cid: 'bafkreitampered',
		})
		await expect(copySite({ source, destination, siteName: SITE, ifExists: 'refuse' })).rejects.toMatchObject({
			kind: 'failed',
			step: 'transfer_blob',
		})
		expect(destination.callsOf('putRecord')).toEqual([])
	})

	test('fails closed on a missing or cyclic source SubFS record, and on a missing site', async () => {
		const destination = newRepo('bob')
		const missing = newRepo('alice')
		await deploy(
			missing,
			manyFiles(250, 'icons', (index) => `${index}.svg`),
		)
		missing.records.delete(`place.wisp.subfs/${missing.rkeys('place.wisp.subfs')[0]}`)
		await expect(copySite({ source: missing, destination, siteName: SITE, ifExists: 'refuse' })).rejects.toMatchObject({
			kind: 'failed',
			step: 'read_source',
		})

		const cyclic = newRepo('alice')
		const loop = {
			name: 'loop',
			node: { $type: 'place.wisp.subfs#subfs', type: 'subfs', subject: `at://${cyclic.did}/place.wisp.subfs/a` },
		}
		await cyclic.putRecord('place.wisp.subfs', 'a', {
			$type: 'place.wisp.subfs',
			root: { type: 'directory', entries: [loop] },
			createdAt: 'x',
		})
		await cyclic.putRecord('place.wisp.fs', SITE, {
			$type: 'place.wisp.fs',
			site: SITE,
			root: { type: 'directory', entries: [{ ...loop, node: { ...loop.node, $type: 'place.wisp.fs#subfs' } }] },
			createdAt: 'x',
		})
		await expect(copySite({ source: cyclic, destination, siteName: SITE, ifExists: 'refuse' })).rejects.toMatchObject({
			kind: 'failed',
			step: 'read_source',
		})

		await expect(
			copySite({ source: newRepo('nobody'), destination, siteName: SITE, ifExists: 'refuse' }),
		).rejects.toMatchObject({ kind: 'not_found' })
		expect(destination.callsOf('putRecord')).toEqual([])
		expect(destination.callsOf('uploadBlob')).toEqual([])
	})

	test('copying within one repo needs a new name and never deletes the source site records', async () => {
		const repo = newRepo('alice')
		await deploy(repo, manyFiles(300, 'icons'))
		await expect(
			copySite({ source: repo, destination: repo, siteName: SITE, ifExists: 'replace' }),
		).rejects.toMatchObject({ kind: 'invalid', rule: 'same_site' })
		const sourceSubfs = repo.rkeys('place.wisp.subfs')
		await copySite({ source: repo, destination: repo, siteName: SITE, targetSiteName: 'copy', ifExists: 'refuse' })
		for (const rkey of sourceSubfs) expect(repo.rkeys('place.wisp.subfs')).toContain(rkey)
		expect([...(await servedFiles(repo, 'copy'))].sort()).toEqual([...(await servedFiles(repo, SITE))].sort())
	})

	test('abort while transferring writes no records', async () => {
		const source = newRepo('alice')
		const destination = newRepo('bob')
		await deploy(source, manyFiles(20, 'd'))
		const controller = new AbortController()
		destination.intercept = (call) => {
			if (call.op === 'uploadBlob' && destination.callsOf('uploadBlob').length === 5) controller.abort()
		}
		await expect(
			copySite({ source, destination, siteName: SITE, ifExists: 'refuse', signal: controller.signal }),
		).rejects.toMatchObject({ kind: 'aborted' })
		expect(destination.callsOf('putRecord')).toEqual([])
	})
})
