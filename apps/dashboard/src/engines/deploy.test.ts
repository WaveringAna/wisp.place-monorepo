import { describe, expect, test } from 'bun:test'
import { gunzipSync, gzipSync } from 'node:zlib'
import type { DeployProgress, SiteCodec } from '@wispplace/site-records'
import type { UploadLimits } from '../data/account'
import { deployErrorText, deployPublic, limitProblem, pdsRefusedSize, uploadPrivate } from './deploy'
import { followRollout, type Rollout } from './rollout'
import { ANA, createWorld } from './test-world'

const MB = 1024 * 1024
const LIMITS: UploadLimits = {
	siteBytes: 300 * MB,
	fileBytes: 100 * MB,
	fileCount: 2000,
	privateSiteBytes: 100 * MB,
	privateSiteFileCount: 2000,
}

/** The server's own gzip and hash, standing in for the page's worker. */
const codec: SiteCodec = {
	gzip: async (bytes) => new Uint8Array(gzipSync(bytes, { level: 9 })),
	sha256: async (bytes) => new Uint8Array(await crypto.subtle.digest('SHA-256', bytes as Uint8Array<ArrayBuffer>)),
}

/** A file as a folder picker hands it over: its path under the chosen folder beside its name. */
const picked = (path: string, content: string, type = 'text/html'): File => {
	const file = new File([content], path.split('/').pop() ?? path, { type })
	Object.defineProperty(file, 'webkitRelativePath', { value: path })
	return file
}

const zine = () => [
	picked('zine/index.html', '<h1>zine</h1>'),
	picked('zine/css/site.css', 'body { margin: 0 }', 'text/css'),
	picked('zine/img/cat.png', 'not really a png', 'image/png'),
]

interface Entry {
	name: string
	node: { type: string; entries?: Entry[] }
}

/** Every file path a site's manifest names, sorted. */
const paths = (world: ReturnType<typeof createWorld>, rkey: string): string[] => {
	const walk = (entries: readonly Entry[], prefix: string): string[] =>
		entries.flatMap((entry) =>
			entry.node.type === 'directory'
				? walk(entry.node.entries ?? [], `${prefix}${entry.name}/`)
				: [`${prefix}${entry.name}`],
		)
	const manifest = world.manifest(ANA, rkey)?.value as { root?: { entries?: Entry[] } } | undefined
	return walk(manifest?.root?.entries ?? [], '').sort()
}

describe('deploying from the browser', () => {
	test("writes the picked folder's contents at the site root, straight to the account's pds", async () => {
		const world = createWorld()
		const result = await deployPublic({ clients: world.ana, codec, siteName: 'zine', files: zine(), limits: LIMITS })

		expect(paths(world, 'zine')).toEqual(['css/site.css', 'img/cat.png', 'index.html'])
		expect([result.fileCount, result.uploadedCount, result.reusedCount]).toEqual([3, 3, 0])
		expect(result.cid).toBe(world.manifest(ANA, 'zine')?.cid ?? '')
		expect(world.listed(ANA, 'zine')).toBe(true)
		// Text is stored compressed, and decompresses to what was picked.
		const stored = [...(world.state.blobs.get(ANA)?.values() ?? [])].map((blob) => blob.bytes)
		const html = stored.find((bytes) => bytes[0] === 0x1f && gunzipSync(bytes).toString() === '<h1>zine</h1>')
		expect(html).toBeDefined()
	})

	test('a second deploy uploads only what changed', async () => {
		const world = createWorld()
		await deployPublic({ clients: world.ana, codec, siteName: 'zine', files: zine(), limits: LIMITS })
		const changed = [...zine().slice(1), picked('zine/index.html', '<h1>second issue</h1>')]
		const events: DeployProgress[] = []
		const result = await deployPublic({
			clients: world.ana,
			codec,
			siteName: 'zine',
			files: changed,
			limits: LIMITS,
			onProgress: (event) => events.push(event),
		})
		expect([result.uploadedCount, result.reusedCount]).toEqual([1, 2])
		const finished = events.flatMap((event) => (event.type === 'file' && event.status !== 'started' ? [event] : []))
		expect(finished.map((event) => `${event.label}:${event.status}`).sort()).toEqual([
			'css/site.css:reused',
			'img/cat.png:reused',
			'index.html:uploaded',
		])
	})

	test('leaves out what .wispignore names, and says so', async () => {
		const world = createWorld()
		const files = [
			...zine(),
			picked('zine/.wispignore', 'drafts/\n', 'text/plain'),
			picked('zine/drafts/wip.html', 'wip'),
		]
		const result = await deployPublic({ clients: world.ana, codec, siteName: 'zine', files, limits: LIMITS })
		expect(paths(world, 'zine')).toEqual(['css/site.css', 'img/cat.png', 'index.html'])
		expect(result.skippedCount).toBe(2)
		expect(result.skipped.map((file) => file.name).sort()).toEqual(['.wispignore', 'drafts/wip.html'])
	})

	test('with no files it creates the site empty', async () => {
		const world = createWorld()
		const result = await deployPublic({ clients: world.ana, codec, siteName: 'soon', files: [], limits: LIMITS })
		expect(result.fileCount).toBe(0)
		expect(paths(world, 'soon')).toEqual([])
	})

	test('hands on the written record, which can be followed until a newer deploy replaces it', async () => {
		const world = createWorld()
		const deploy = () => deployPublic({ clients: world.ana, codec, siteName: 'zine', files: zine(), limits: LIMITS })
		const follow = async ({ uri, cid }: { uri: string; cid: string }) => {
			const seen: Rollout[] = []
			await followRollout({
				clients: world.ana,
				manifest: { did: ANA, uri, cid },
				signal: new AbortController().signal,
				onChange: (rollout) => seen.push(rollout),
			})
			return seen
		}
		const first = await deploy()
		expect(first.uri).toBe(`at://${ANA}/place.wisp.fs/zine`)
		expect(await follow(first)).toEqual([{ status: 'live' }])
		const second = await deploy()
		expect(await follow(first)).toEqual([{ status: 'superseded' }])
		expect(await follow(second)).toEqual([{ status: 'live' }])
	})

	test('puts a new site under the chosen subdomain', async () => {
		const world = createWorld()
		world.state.wispDomains.set('main.wisp.place', { did: ANA, siteRkey: null, sitesDefault: true, createdAt: 1 })
		world.state.wispDomains.set('zines.wisp.place', { did: ANA, siteRkey: null, sitesDefault: false, createdAt: 2 })
		const result = await deployPublic({
			clients: world.ana,
			codec,
			siteName: 'zine',
			files: zine(),
			limits: LIMITS,
			pin: 'zines.wisp.place',
		})
		expect(result.pinFailure).toBeUndefined()
		expect(world.state.pins.get(ANA)?.get('zine')).toBe('zines.wisp.place')
	})

	test('a site that deployed but could not be placed still counts as deployed', async () => {
		const world = createWorld()
		const result = await deployPublic({
			clients: world.ana,
			codec,
			siteName: 'zine',
			files: zine(),
			limits: LIMITS,
			pin: 'someone-elses.wisp.place',
		})
		expect(world.manifest(ANA, 'zine')).toBeDefined()
		expect(result.pinFailure).toBe('domain not found')
	})

	test('a pds that refuses a file for its size fails the deploy and leaves no site', async () => {
		const world = createWorld({ blobLimit: 64 })
		const files = [picked('zine/index.html', '<h1>zine</h1>'), picked('zine/big.png', 'x'.repeat(4096), 'image/png')]
		const failure = await deployPublic({ clients: world.ana, codec, siteName: 'zine', files, limits: LIMITS }).catch(
			(error: unknown) => error,
		)
		expect(pdsRefusedSize(failure)).toBe(true)
		expect(deployErrorText(failure)).toBe('the pds refused a file for its size')
		expect(world.manifest(ANA, 'zine')).toBeUndefined()
	})

	test('a file that cannot be compressed is said to be that, not blamed on the pds', async () => {
		const world = createWorld()
		const broken: SiteCodec = { ...codec, gzip: () => Promise.reject(new Error('no compressor')) }
		const failure = await deployPublic({
			clients: world.ana,
			codec: broken,
			siteName: 'zine',
			files: zine(),
			limits: LIMITS,
		}).catch((error: unknown) => error)
		expect(deployErrorText(failure)).toBe('a file could not be compressed')
		expect(world.manifest(ANA, 'zine')).toBeUndefined()
	})

	test('stops when asked, before anything is written', async () => {
		const world = createWorld()
		const stop = new AbortController()
		stop.abort()
		const failure = await deployPublic({
			clients: world.ana,
			codec,
			siteName: 'zine',
			files: zine(),
			limits: LIMITS,
			signal: stop.signal,
		}).catch((error: unknown) => error)
		expect(deployErrorText(failure)).toBe('stopped')
		expect(world.manifest(ANA, 'zine')).toBeUndefined()
	})

	test('refuses files the library would, in words', async () => {
		const world = createWorld()
		const clash = [picked('zine/a', 'file'), picked('zine/a/b.html', 'inside')]
		const failure = await deployPublic({
			clients: world.ana,
			codec,
			siteName: 'zine',
			files: clash,
			limits: LIMITS,
		}).catch((error: unknown) => error)
		expect(deployErrorText(failure)).toBe('two files share a path, or a file has the same name as a folder')
	})
})

describe('what may be uploaded', () => {
	const sized = (name: string, bytes: number): File => {
		const file = new File([], name)
		Object.defineProperty(file, 'size', { value: bytes })
		return file
	}

	test('says which limit is in the way, and nothing when none is', () => {
		expect(limitProblem([sized('a.html', 10)], LIMITS, false)).toBeNull()
		expect(limitProblem([sized('film.mp4', 150 * MB)], LIMITS, false)).toBe('film.mp4 is over 100 MB')
		expect(limitProblem([sized('a.mp4', 150 * MB), sized('b.mp4', 150 * MB)], LIMITS, false)).toBe(
			'2 files are over 100 MB each',
		)
		expect(
			limitProblem(
				Array.from({ length: 4 }, (_, index) => sized(`${index}.bin`, 90 * MB)),
				LIMITS,
				false,
			),
		).toBe('over 300 MB in total')
		expect(
			limitProblem(
				Array.from({ length: 2001 }, (_, index) => sized(`${index}`, 1)),
				LIMITS,
				false,
			),
		).toBe('2001 files, and a site holds 2000 at most')
	})

	test('a private site has one limit for the whole of it', () => {
		expect(limitProblem([sized('film.mp4', 90 * MB)], LIMITS, true)).toBeNull()
		expect(limitProblem([sized('film.mp4', 150 * MB)], LIMITS, true)).toBe('over 100 MB in total')
	})
})

describe('uploading privately', () => {
	test('sends the files to wisp under their paths, with the expiry asked for', async () => {
		const world = createWorld()
		const created = await uploadPrivate({ clients: world.ana, name: 'client preview', files: zine(), expiryMinutes: 0 })
		const row = world.state.privateSites.get(created.siteId)
		expect(row).toMatchObject({ did: ANA, name: 'client preview', fileCount: 3, expiresAt: null })
		expect(created.url).toContain(created.siteId)
		// Nothing of it goes to the account's own repository.
		expect(world.state.blobs.get(ANA)?.size ?? 0).toBe(0)
	})

	test("keeps wisp's default expiry unless told otherwise", async () => {
		const world = createWorld({ now: () => 1_000_000 })
		const created = await uploadPrivate({ clients: world.ana, name: 'draft', files: zine() })
		expect(world.state.privateSites.get(created.siteId)?.expiresAt).toBe(1_000_000 + 7 * 24 * 60 * 60_000)
	})
})
