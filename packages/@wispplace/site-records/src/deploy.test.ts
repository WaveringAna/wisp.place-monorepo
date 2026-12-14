import { describe, expect, test } from 'bun:test'
import { gunzipSync } from 'node:zlib'
import { extractBlobCid } from '@wispplace/atproto-utils'
import type { FsDirectory, JsonBlobRef } from '@wispplace/fs-utils/site-tree'
import { parseLexiconJson } from '@wispplace/lexicons/public-json'
import { validateRecord as validateFsRecord } from '@wispplace/lexicons/types/place/wisp/fs'
import { validateRecord as validateSubfsRecord } from '@wispplace/lexicons/types/place/wisp/subfs'
import { createEmptySite, type DeployProgress, deploySite } from './deploy'
import { SiteRecordsError } from './errors'
import type { SiteFile } from './files'
import { INLINE_FILE_COUNT_TARGET, MAX_MANIFEST_SIZE, planManifest } from './plan'
import { RepoError } from './ports'
import { newRepo, nodeCodec, servedFiles, siteFile } from './test-support'
import { blobCid, type MemoryRepo } from './testing'

const SITE = 'site'

async function deploy(
	repo: MemoryRepo,
	files: readonly SiteFile[],
	extra: Partial<Parameters<typeof deploySite>[0]> = {},
) {
	return await deploySite({ repo, codec: nodeCodec, siteName: SITE, files, retryDelayMs: () => 0, ...extra })
}

function manifest(repo: MemoryRepo) {
	return repo.value('place.wisp.fs', SITE)
}

function fileNode(repo: MemoryRepo, path: string): Record<string, unknown> {
	let directory: FsDirectory<JsonBlobRef> = manifest(repo).root
	const parts = path.split('/')
	for (const part of parts.slice(0, -1)) {
		const entry = directory.entries.find((candidate) => candidate.name === part)!
		directory = entry.node as FsDirectory<JsonBlobRef>
	}
	return directory.entries.find((entry) => entry.name === parts[parts.length - 1])!.node as unknown as Record<
		string,
		unknown
	>
}

async function expectValidRecords(repo: MemoryRepo): Promise<void> {
	expect(validateFsRecord(parseLexiconJson(manifest(repo))).success).toBe(true)
	for (const rkey of repo.rkeys('place.wisp.subfs')) {
		expect(validateSubfsRecord(parseLexiconJson(repo.value('place.wisp.subfs', rkey))).success).toBe(true)
	}
}

async function expectServes(repo: MemoryRepo, files: readonly SiteFile[]): Promise<void> {
	const served = await servedFiles(repo, SITE)
	expect([...served.keys()].sort()).toEqual(files.map((file) => file.path).sort())
}

function manyFiles(count: number, directory = '', name = (index: number) => `${index}.txt`) {
	return Array.from({ length: count }, (_, index) =>
		siteFile(directory ? `${directory}/${name(index)}` : name(index), `body ${directory} ${index}`),
	)
}

describe('deploySite records', () => {
	test('writes the manifest shape the dashboard always has, with per-file encoding', async () => {
		const repo = newRepo()
		const files = [
			siteFile('index.html', '<h1>hi</h1>', 'text/html'),
			siteFile('_redirects', '/a /b 301', 'text/plain'),
			siteFile('img/logo.png', new Uint8Array([137, 80, 78, 71]), 'image/png'),
			siteFile('sound.wav', new Uint8Array(64).fill(1), 'audio/wav'),
		]
		const result = await deploy(repo, files)
		expect(result).toMatchObject({ fileCount: 4, uploadedCount: 4, reusedCount: 0, base64Fallback: false })

		const record = manifest(repo)
		expect(Object.keys(record).sort()).toEqual(['$type', 'createdAt', 'fileCount', 'root', 'site'])
		expect(record).toMatchObject({ $type: 'place.wisp.fs', site: SITE, fileCount: 4 })
		expect(record.root.$type).toBe('place.wisp.fs#directory')
		expect(record.root.entries.map((entry: { name: string }) => entry.name)).toEqual([
			'index.html',
			'_redirects',
			'sound.wav',
			'img',
		])
		const html = fileNode(repo, 'index.html')
		expect(Object.keys(html).sort()).toEqual(['$type', 'base64', 'blob', 'encoding', 'mimeType', 'type'])
		expect(html).toMatchObject({
			$type: 'place.wisp.fs#file',
			type: 'file',
			encoding: 'gzip',
			mimeType: 'text/html',
			base64: false,
		})
		// Never compressed, so no encoding or mimeType on the node.
		expect(Object.keys(fileNode(repo, '_redirects')).sort()).toEqual(['$type', 'base64', 'blob', 'type'])
		expect(fileNode(repo, 'img/logo.png')).not.toHaveProperty('encoding')
		expect(fileNode(repo, 'sound.wav')).toMatchObject({ encoding: 'gzip', mimeType: 'audio/wav' })

		const uploads = repo.callsOf('uploadBlob').map((call) => call.mimeType)
		expect(uploads).toEqual(['application/octet-stream', 'text/plain', 'image/png', 'application/octet-stream'])
		await expectValidRecords(repo)
	})

	test('stores the uncompressed bytes for _redirects and gzip bytes for compressible files', async () => {
		const repo = newRepo()
		await deploy(repo, [siteFile('_redirects', '/x /y'), siteFile('a.css', 'body{}', 'text/css')])
		const redirects = repo.blobs.get(extractBlobCid(fileNode(repo, '_redirects').blob)!)!
		expect(new TextDecoder().decode(redirects.bytes)).toBe('/x /y')
		const css = repo.blobs.get(extractBlobCid(fileNode(repo, 'a.css').blob)!)!
		expect(Array.from(css.bytes.slice(0, 2))).toEqual([0x1f, 0x8b])
		expect(new TextDecoder().decode(gunzipSync(css.bytes))).toBe('body{}')
	})

	test('creates an empty site with a root that has no $type, as before', async () => {
		const repo = newRepo()
		await createEmptySite({ repo, siteName: SITE })
		expect(manifest(repo)).toMatchObject({ fileCount: 0, root: { type: 'directory', entries: [] } })
		expect(manifest(repo).root).not.toHaveProperty('$type')
		expect(repo.callsOf('putRecord')[0]!.swapRecord).toBeNull()
	})

	test('rejects invalid site names and unsafe paths before touching the repo', async () => {
		const repo = newRepo()
		for (const [siteName, files] of [
			['a/b', []],
			[SITE, [siteFile('__subfs_1/x', 'x')]],
			[SITE, [siteFile('a', 'x'), siteFile('a/b', 'y')]],
			[SITE, [siteFile('../x', 'x')]],
		] as const) {
			const error = await deploySite({ repo, codec: nodeCodec, siteName, files }).catch((caught) => caught)
			expect(error).toBeInstanceOf(SiteRecordsError)
			expect(error.kind).toBe('invalid')
		}
		expect(repo.calls).toEqual([])
	})

	test('fails with size_mismatch when a file changed after validation', async () => {
		const repo = newRepo()
		const file = { ...siteFile('a.txt', 'abc'), size: 10 }
		await expect(deploy(repo, [file])).rejects.toMatchObject({ kind: 'invalid', rule: 'size_mismatch' })
		expect(repo.callsOf('putRecord')).toEqual([])
	})
})

describe('deploySite reuse', () => {
	test('reuses unchanged blobs by path and CID, including files that live in SubFS records', async () => {
		const repo = newRepo()
		const first = [...manyFiles(260, 'assets'), ...manyFiles(30)]
		await deploy(repo, first)
		expect(repo.rkeys('place.wisp.subfs').length).toBeGreaterThan(0)
		const uploadsBefore = repo.callsOf('uploadBlob').length

		const changed = new Set(['assets/3.txt', '7.txt'])
		const second = first.map((file) => (changed.has(file.path) ? siteFile(file.path, `changed ${file.path}`) : file))
		second.push(siteFile('new.txt', 'new'))
		const events: DeployProgress[] = []
		const result = await deploy(repo, second, { onProgress: (event) => events.push(event) })

		expect(result).toMatchObject({ fileCount: 291, uploadedCount: 3, reusedCount: 288 })
		const uploaded = repo.callsOf('uploadBlob').slice(uploadsBefore)
		expect(uploaded).toHaveLength(3)
		const served = await servedFiles(repo, SITE)
		for (const file of second) {
			const bytes = new Uint8Array(await file.source.arrayBuffer())
			expect(served.get(file.path)).toBe(await blobCid(await nodeCodec.gzip(bytes)))
		}
		expect(events.filter((event) => event.type === 'file' && event.status === 'reused')).toHaveLength(288)
	})

	test('reuse works with plain JSON blob refs read back from the repo (the browser representation)', async () => {
		const repo = newRepo()
		await deploy(repo, [siteFile('a.txt', 'same')])
		// MemoryRepo returns JSON: blob refs are { $type, ref: { $link }, ... }, not BlobRef instances.
		const before = fileNode(repo, 'a.txt').blob
		const result = await deploy(repo, [siteFile('a.txt', 'same')])
		expect(result.reusedCount).toBe(1)
		expect(fileNode(repo, 'a.txt').blob).toEqual(before)
	})

	test('never reuses a blob whose bytes changed, or one at another path', async () => {
		const repo = newRepo()
		await deploy(repo, [siteFile('a.txt', 'one'), siteFile('b.txt', 'two')])
		const result = await deploy(repo, [siteFile('a.txt', 'two'), siteFile('c.txt', 'one')])
		expect(result).toMatchObject({ uploadedCount: 2, reusedCount: 0 })
	})

	test('fails closed when the current root cannot be read, before any upload', async () => {
		const repo = newRepo()
		repo.intercept = (call) => {
			if (call.op === 'getRecord') throw new RepoError({ status: 500 })
		}
		await expect(deploy(repo, [siteFile('a.txt', 'a')])).rejects.toMatchObject({
			kind: 'failed',
			step: 'read_existing',
		})
		expect(repo.callsOf('uploadBlob')).toEqual([])
	})

	test('an unreadable owned SubFS record only costs reuse, and is still deleted after the next commit', async () => {
		const repo = newRepo()
		await deploy(repo, manyFiles(250))
		const [subfs] = repo.rkeys('place.wisp.subfs')
		const warnings: string[] = []
		repo.intercept = (call) => {
			if (call.op === 'getRecord' && call.collection === 'place.wisp.subfs') throw new RepoError({ status: 500 })
		}
		const result = await deploy(repo, manyFiles(250), { onWarning: (warning) => warnings.push(warning.kind) })
		expect(warnings).toEqual(['subfs_reuse_fetch_failed'])
		expect(result.reusedCount).toBe(150)
		expect(repo.rkeys('place.wisp.subfs')).not.toContain(subfs)
	})
})

describe('deploySite manifest splitting', () => {
	test(`keeps ${INLINE_FILE_COUNT_TARGET} root files inline and splits at one more`, async () => {
		const atTarget = newRepo()
		await deploy(atTarget, manyFiles(INLINE_FILE_COUNT_TARGET))
		expect(atTarget.rkeys('place.wisp.subfs')).toEqual([])

		const over = newRepo()
		const files = manyFiles(INLINE_FILE_COUNT_TARGET + 1)
		await deploy(over, files)
		const root = manifest(over).root
		const subfsEntries = root.entries.filter((entry: any) => entry.node.type === 'subfs')
		expect(subfsEntries).toEqual([
			{
				name: '__subfs_1_0',
				node: { $type: 'place.wisp.fs#subfs', type: 'subfs', subject: expect.any(String), flat: true },
			},
		])
		const record = over.value('place.wisp.subfs', over.rkeys('place.wisp.subfs')[0]!)
		expect(record).toMatchObject({ $type: 'place.wisp.subfs', fileCount: 100 })
		expect(record.root.entries[0].node.$type).toBe('place.wisp.subfs#file')
		expect(manifest(over).fileCount).toBe(INLINE_FILE_COUNT_TARGET + 1)
		await expectServes(over, files)
		await expectValidRecords(over)
	})

	test('moves a directory that fits one record out whole, keeping its name (flat: false)', async () => {
		const repo = newRepo()
		const files = [...manyFiles(210, 'docs'), siteFile('index.html', 'i', 'text/html')]
		await deploy(repo, files)
		const docs = manifest(repo).root.entries.find((entry: any) => entry.name === 'docs')
		expect(docs.node).toEqual({ $type: 'place.wisp.fs#subfs', type: 'subfs', subject: expect.any(String), flat: false })
		expect(repo.rkeys('place.wisp.subfs')).toHaveLength(1)
		await expectServes(repo, files)
	})

	test('chunks a directory too large for one record into flat __subfs_<split>_<chunk> entries', async () => {
		const repo = newRepo()
		const files = manyFiles(600, 'icons', (index) => `icon-${index}-${'x'.repeat(80)}.svg`)
		await deploy(repo, files)
		const icons = manifest(repo).root.entries.find((entry: any) => entry.name === 'icons')
		const names = icons.node.entries.map((entry: any) => entry.name)
		expect(names.length).toBeGreaterThan(1)
		expect(names).toEqual(names.map((_: string, index: number) => `__subfs_1_${index}`))
		for (const rkey of repo.rkeys('place.wisp.subfs')) {
			expect(JSON.stringify(repo.value('place.wisp.subfs', rkey)).length).toBeLessThan(75 * 1024)
		}
		await expectServes(repo, files)
		await expectValidRecords(repo)
	})

	test('splits an oversized child before its parent', async () => {
		const repo = newRepo()
		const icons = manyFiles(600, 'assets/icons', (index) => `icon-${index}-${'x'.repeat(80)}.svg`)
		const files = [
			siteFile('index.html', 'i', 'text/html'),
			siteFile('assets/app.js', 'a', 'text/javascript'),
			...icons,
		]
		await deploy(repo, files)
		const assets = manifest(repo).root.entries.find((entry: any) => entry.name === 'assets')
		expect(assets.node.type).toBe('directory')
		await expectServes(repo, files)
	})

	test('moves a directory that already holds chunk references, as nested SubFS records', async () => {
		// docs/icons is chunked first; docs still holds 300 inline files and must
		// move out with references to those chunks inside it. Before the planner
		// learned this, such a site failed to deploy at all.
		const repo = newRepo()
		const files = [
			...manyFiles(600, 'docs/icons', (index) => `icon-${index}-${'x'.repeat(80)}.svg`),
			...manyFiles(300, 'docs'),
		]
		await deploy(repo, files)
		const docs = manifest(repo).root.entries.find((entry: any) => entry.name === 'docs')
		expect(docs.node.entries.every((entry: any) => entry.node.type === 'subfs')).toBe(true)
		const nested = repo.rkeys('place.wisp.subfs').map((rkey) => JSON.stringify(repo.value('place.wisp.subfs', rkey)))
		expect(nested.some((record) => record.includes('"place.wisp.subfs#subfs"'))).toBe(true)
		await expectServes(repo, files)
		await expectValidRecords(repo)

		// A redeploy still reuses every blob, including those behind nested records.
		const again = await deploy(repo, files)
		expect(again).toMatchObject({ reusedCount: 900, detachedSubfsDeleted: nested.length })
	})

	test('keeps a whole-directory reference intact when its parent moves too', async () => {
		// A folder moved out whole (flat: false) inside a folder that moves later:
		// in a place.wisp.subfs record it must become a folder holding a splice.
		const blob: JsonBlobRef = {
			$type: 'blob',
			ref: { $link: 'bafkreie56uer6qjm7mqckb52xtd3mecy77t5axnumzdcnhjzpcwiin6zue' },
			mimeType: 'text/plain',
			size: 1,
		}
		const files = Array.from({ length: 300 }, (_, index) => ({
			name: `${index}.txt`,
			node: { $type: 'place.wisp.fs#file' as const, type: 'file' as const, blob, base64: false },
		}))
		const moved = {
			$type: 'place.wisp.fs#subfs' as const,
			type: 'subfs' as const,
			subject: 'at://did:plc:x/place.wisp.subfs/old',
			flat: false,
		}
		const root: FsDirectory<JsonBlobRef> = {
			$type: 'place.wisp.fs#directory',
			type: 'directory',
			entries: [
				{
					name: 'site',
					node: {
						$type: 'place.wisp.fs#directory',
						type: 'directory',
						entries: [...files, { name: 'old', node: moved }],
					},
				},
			],
		}
		const written: unknown[] = []
		const planned = await planManifest('s', root, 300, async (record) => {
			written.push(record)
			return 'at://did:plc:x/place.wisp.subfs/new'
		})
		expect(planned.entries).toEqual([
			{
				name: 'site',
				node: {
					$type: 'place.wisp.fs#subfs',
					type: 'subfs',
					subject: 'at://did:plc:x/place.wisp.subfs/new',
					flat: false,
				},
			},
		])
		const old = (written[0] as any).root.entries.find((entry: any) => entry.name === 'old')
		expect(old.node).toEqual({
			$type: 'place.wisp.subfs#directory',
			type: 'directory',
			entries: [
				{ name: '__subfs_0', node: { $type: 'place.wisp.subfs#subfs', type: 'subfs', subject: moved.subject } },
			],
		})
		// The input tree is not modified.
		expect(root.entries[0]!.node).toMatchObject({ entries: expect.arrayContaining([{ name: 'old', node: moved }]) })
	})

	test('splits on manifest size alone when few files have long entries', async () => {
		const repo = newRepo()
		// One file per long-named folder: under the file target, over the size ceiling.
		const files = manyFiles(199, '', (index) => `${index}-${'d'.repeat(240)}/${index}-${'f'.repeat(240)}.txt`)
		expect(files.length).toBeLessThan(INLINE_FILE_COUNT_TARGET)
		await deploy(repo, files)
		expect(repo.rkeys('place.wisp.subfs').length).toBeGreaterThan(0)
		expect(JSON.stringify(manifest(repo)).length).toBeLessThanOrEqual(MAX_MANIFEST_SIZE)
		await expectServes(repo, files)
	})
})

describe('deploySite commit safety', () => {
	test('a root changed since it was read fails with conflict and removes the records this deploy wrote', async () => {
		const repo = newRepo()
		await deploy(repo, [siteFile('a.txt', 'a')])
		repo.intercept = async (call) => {
			if (call.op === 'putRecord' && call.collection === 'place.wisp.fs') {
				repo.intercept = undefined
				await repo.putRecord('place.wisp.fs', SITE, {
					$type: 'place.wisp.fs',
					site: SITE,
					root: { type: 'directory', entries: [] },
					createdAt: 'x',
				})
			}
		}
		const error = await deploy(repo, manyFiles(250)).catch((caught) => caught)
		expect(error).toMatchObject({ kind: 'conflict', step: 'commit' })
		expect(repo.rkeys('place.wisp.subfs')).toEqual([])
		// No base64 retry for a conflict.
		expect(repo.callsOf('putRecord').filter((call) => call.collection === 'place.wisp.fs')).toHaveLength(3)
	})

	test('a new site is written with swapRecord null, so two first deploys cannot both win', async () => {
		const repo = newRepo()
		const results = await Promise.allSettled([
			deploy(repo, [siteFile('a.txt', 'a')]),
			deploy(repo, [siteFile('b.txt', 'b')]),
		])
		expect(results.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
		const rejected = results.find((result) => result.status === 'rejected') as PromiseRejectedResult
		expect(rejected.reason).toMatchObject({ kind: 'conflict' })
		expect(repo.callsOf('putRecord').map((call) => call.swapRecord)).toEqual([null, null])
	})

	test('cleans up generated SubFS records when the commit fails, but keeps them if a committed root uses them', async () => {
		const repo = newRepo()
		repo.intercept = (call) => {
			if (call.op === 'putRecord' && call.collection === 'place.wisp.fs')
				throw new RepoError({ status: 400, error: 'InvalidRecord' })
		}
		await expect(deploy(repo, manyFiles(250))).rejects.toMatchObject({ kind: 'failed', step: 'commit' })
		expect(repo.rkeys('place.wisp.subfs')).toEqual([])

		// The root write times out but landed: its SubFS records must survive. The
		// fallback's own retry then loses the swap, and its records are removed.
		const landed = newRepo()
		landed.intercept = async (call) => {
			if (call.op === 'putRecord' && call.collection === 'place.wisp.fs') {
				landed.intercept = undefined
				await landed.putRecord(call.collection, call.rkey, call.record as object)
				throw new RepoError({ status: 504 })
			}
		}
		await expect(deploy(landed, manyFiles(250))).rejects.toMatchObject({ kind: 'conflict' })
		expect(landed.rkeys('place.wisp.subfs')).toHaveLength(1)
		const live = manifest(landed).root.entries.find((entry: any) => entry.node.type === 'subfs')
		expect(landed.rkeys('place.wisp.subfs').map((rkey) => `at://${landed.did}/place.wisp.subfs/${rkey}`)).toContain(
			live.node.subject,
		)
	})

	test("deletes the replaced site's SubFS records, nested ones included, only after the commit", async () => {
		const repo = newRepo()
		await deploy(
			repo,
			manyFiles(600, 'icons', (index) => `icon-${index}-${'x'.repeat(80)}.svg`),
		)
		const old = repo.rkeys('place.wisp.subfs')
		expect(old.length).toBeGreaterThan(1)
		const result = await deploy(repo, [siteFile('index.html', 'new', 'text/html')])
		expect(result.detachedSubfsDeleted).toBe(old.length)
		expect(repo.rkeys('place.wisp.subfs')).toEqual([])
		const rootWrite = repo.calls
			.map((call) => call.op === 'putRecord' && call.collection === 'place.wisp.fs')
			.lastIndexOf(true)
		const firstDelete = repo.calls.findIndex((call) => call.op === 'deleteRecord')
		expect(firstDelete).toBeGreaterThan(rootWrite)
	})

	test('the base64 fallback re-uploads compressed text as base64 and commits again', async () => {
		const repo = newRepo()
		let rootWrites = 0
		repo.intercept = (call) => {
			if (call.op === 'putRecord' && call.collection === 'place.wisp.fs' && rootWrites++ === 0)
				throw new RepoError({ status: 500 })
		}
		const phases: string[] = []
		const files = [
			siteFile('index.html', '<p>x</p>', 'text/html'),
			siteFile('data.json', '{"a":1}', 'application/json'),
			siteFile('icon.svg', '<svg/>', 'image/svg+xml'),
			siteFile('sound.wav', new Uint8Array(32), 'audio/wav'),
			siteFile('logo.png', new Uint8Array([1, 2]), 'image/png'),
			siteFile('_redirects', '/a /b'),
		]
		const result = await deploy(repo, files, {
			onProgress: (event) => event.type === 'phase' && phases.push(event.phase),
		})
		expect(result.base64Fallback).toBe(true)
		expect(phases).toEqual(['loading', 'uploading', 'planning', 'committing', 'fallback', 'planning', 'committing'])
		expect(fileNode(repo, 'index.html')).toMatchObject({ encoding: 'gzip', mimeType: 'text/html', base64: true })
		expect(fileNode(repo, 'data.json')).toMatchObject({ base64: true })
		// SVG and WAV are compressed but not text to mime-db; PNG and _redirects are not compressed.
		for (const path of ['icon.svg', 'sound.wav', 'logo.png', '_redirects'])
			expect(fileNode(repo, path).base64).toBe(false)
		const html = repo.blobs.get(extractBlobCid(fileNode(repo, 'index.html').blob)!)!
		expect(html.mimeType).toBe('application/octet-stream')
		const gzipped = Buffer.from(new TextDecoder().decode(html.bytes), 'base64')
		expect(new TextDecoder().decode(gunzipSync(gzipped))).toBe('<p>x</p>')
	})

	test('no fallback for too_large; one fallback attempt only', async () => {
		const tooLarge = newRepo()
		tooLarge.intercept = (call) => {
			if (call.op === 'putRecord') throw new RepoError({ status: 413 })
		}
		await expect(deploy(tooLarge, [siteFile('a.txt', 'a')])).rejects.toMatchObject({ kind: 'too_large' })
		expect(tooLarge.callsOf('putRecord')).toHaveLength(1)

		const broken = newRepo()
		broken.intercept = (call) => {
			if (call.op === 'putRecord') throw new RepoError({ status: 500 })
		}
		await expect(deploy(broken, [siteFile('a.txt', 'a')])).rejects.toMatchObject({ kind: 'failed' })
		expect(broken.callsOf('putRecord')).toHaveLength(2)
	})
})

describe('deploySite uploads', () => {
	test('retries 408/409/429 with backoff, then succeeds', async () => {
		const repo = newRepo()
		let failures = 0
		repo.intercept = (call) => {
			if (call.op === 'uploadBlob' && failures < 3) throw new RepoError({ status: [408, 409, 429][failures++] })
		}
		const delays: number[] = []
		await deploy(repo, [siteFile('a.txt', 'a')], {
			retryDelayMs: (attempt) => {
				delays.push(attempt)
				return 0
			},
		})
		expect(delays).toEqual([0, 1, 2])
		expect(repo.callsOf('uploadBlob')).toHaveLength(4)
	})

	test('gives up after five attempts, and maps 413 to too_large without retrying', async () => {
		const always = newRepo()
		always.intercept = (call) => {
			if (call.op === 'uploadBlob') throw new RepoError({ status: 429 })
		}
		const warnings: unknown[] = []
		await expect(
			deploy(always, [siteFile('a.txt', 'a')], { onWarning: (warning) => warnings.push(warning) }),
		).rejects.toMatchObject({
			kind: 'failed',
			step: 'upload_blob',
			status: 429,
		})
		expect(always.callsOf('uploadBlob')).toHaveLength(5)
		expect(warnings).toEqual([expect.objectContaining({ kind: 'blob_upload_failed', path: 'a.txt', status: 429 })])

		const large = newRepo()
		large.intercept = (call) => {
			if (call.op === 'uploadBlob') throw new RepoError({ status: 413 })
		}
		await expect(deploy(large, [siteFile('a.txt', 'a')])).rejects.toMatchObject({
			kind: 'too_large',
			step: 'upload_blob',
		})
		expect(large.callsOf('uploadBlob')).toHaveLength(1)
	})

	test('abort during an upload stops before the root commit and starts no cleanup', async () => {
		const repo = newRepo()
		const controller = new AbortController()
		repo.intercept = (call) => {
			if (call.op === 'uploadBlob' && repo.callsOf('uploadBlob').length === 2) controller.abort()
		}
		const files = manyFiles(5)
		await expect(deploy(repo, files, { signal: controller.signal })).rejects.toMatchObject({ kind: 'aborted' })
		expect(repo.callsOf('uploadBlob')).toHaveLength(2)
		expect(repo.callsOf('putRecord')).toEqual([])
		expect(repo.callsOf('deleteRecord')).toEqual([])
		expect(files.slice(2).every((file) => file.reads === 0)).toBe(true)
	})

	test('abort during planning removes nothing and commits nothing', async () => {
		const repo = newRepo()
		const controller = new AbortController()
		repo.intercept = (call) => {
			if (call.op === 'putRecord' && call.collection === 'place.wisp.subfs') controller.abort()
		}
		await expect(deploy(repo, manyFiles(250), { signal: controller.signal })).rejects.toMatchObject({ kind: 'aborted' })
		expect(repo.callsOf('putRecord').filter((call) => call.collection === 'place.wisp.fs')).toEqual([])
		expect(repo.callsOf('deleteRecord')).toEqual([])
	})

	test('a bounded concurrency keeps at most that many files in flight and writes the same records', async () => {
		const sequential = newRepo()
		const files = manyFiles(40, 'd')
		await deploy(sequential, files)

		const parallel = newRepo()
		let inFlight = 0
		let peak = 0
		parallel.intercept = async (call) => {
			if (call.op !== 'uploadBlob') return
			inFlight++
			peak = Math.max(peak, inFlight)
			await Bun.sleep(1)
			inFlight--
		}
		await deploy(parallel, files, { concurrency: 3 })
		expect(peak).toBe(3)
		const strip = (record: any) => ({ ...record, createdAt: undefined })
		expect(strip(manifest(parallel))).toEqual(strip(manifest(sequential)))
	})

	test('reports phases and per-file progress in order with display-safe labels', async () => {
		const repo = newRepo()
		const long = `${'d/'.repeat(100)}file.txt`
		const events: DeployProgress[] = []
		await deploy(repo, [siteFile('a.txt', 'a'), siteFile(long, 'b')], { onProgress: (event) => events.push(event) })
		expect(events).toEqual([
			{ type: 'phase', phase: 'loading', totalFiles: 2 },
			{ type: 'phase', phase: 'uploading', totalFiles: 2 },
			{ type: 'file', status: 'started', index: 0, total: 2, label: 'a.txt' },
			{ type: 'file', status: 'uploaded', index: 0, total: 2, label: 'a.txt' },
			{ type: 'file', status: 'started', index: 1, total: 2, label: expect.stringContaining('…') },
			{ type: 'file', status: 'uploaded', index: 1, total: 2, label: expect.stringContaining('…') },
			{ type: 'phase', phase: 'planning', totalFiles: 2 },
			{ type: 'phase', phase: 'committing', totalFiles: 2 },
		])
		expect((events[4] as { label: string }).label.length).toBeLessThanOrEqual(160)
	})
})
