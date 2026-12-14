import { describe, expect, test } from 'bun:test'
import { type MoveLine, MoveStopped, moveLines, moveSite } from './move-site'
import { ANA, createWorld, NEKO, planFor, privateSite, publicSite } from './test-world'

const DAY = 86_400_000

/** Runs the move and keeps what the log ended up showing, line by line. */
async function run(plan: ReturnType<typeof planFor>, options: { signal?: AbortSignal; waits?: number[] } = {}) {
	let lines = moveLines(plan)
	const report = (id: string, change: Partial<MoveLine>) => {
		lines = lines.map((line) => (line.id === id ? { ...line, ...change } : line))
	}
	const outcome = await moveSite(plan, report, options.signal, options.waits ?? [5, 5, 5]).then(
		(result) => ({ result, stopped: null }),
		(error: unknown) => ({ result: null, stopped: error }),
	)
	return { ...outcome, lines, states: Object.fromEntries(lines.map((line) => [line.id, line.state])) }
}

describe('moving a public site to another account', () => {
	test('copies every file to the other PDS, byte for byte, and only then removes the original', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY, { files: 5 })
		const cids = world.fileCids(ANA, 'blog')

		const { result, states } = await run(planFor(world, publicSite(ANA, 'blog')))

		expect(world.fileCids(NEKO, 'blog')).toEqual(cids)
		for (const cid of cids) expect(world.state.blobs.get(NEKO)?.has(cid)).toBe(true)
		expect(world.manifest(ANA, 'blog')).toBeUndefined()
		expect(world.listed(ANA, 'blog')).toBe(false)
		expect(result?.written).toEqual({ rkey: 'blog', cid: world.manifest(NEKO, 'blog')?.cid ?? '' })
		expect(result?.leftBehind).toEqual([])
		expect(states).toEqual({ read: 'done', copy: 'done', write: 'done', remove: 'done' })
	})

	test('the log shows the whole road before the first step', () => {
		const world = createWorld()
		const lines = moveLines(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.wisp.place'] }))
		expect(lines.map((line) => [line.id, line.state])).toEqual([
			['read', 'todo'],
			['copy', 'todo'],
			['write', 'todo'],
			['domain:blog.wisp.place', 'todo'],
			['remove', 'todo'],
		])
	})

	test('takes a wisp subdomain along, pointed at the copy, without leaving an offer behind', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		world.state.wispDomains.set('blog.wisp.place', { did: ANA, siteRkey: 'blog', sitesDefault: true, createdAt: 1 })

		const { result, states } = await run(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.wisp.place'] }))

		expect(world.state.wispDomains.get('blog.wisp.place')).toMatchObject({ did: NEKO, siteRkey: 'blog' })
		expect(world.state.offers.size).toBe(0)
		expect(result?.leftBehind).toEqual([])
		expect(states['domain:blog.wisp.place']).toBe('done')
	})

	test('keeps trying while wisp has not listed the copy yet', async () => {
		const world = createWorld({ listingDelay: 30 })
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		world.state.wispDomains.set('blog.wisp.place', { did: ANA, siteRkey: 'blog', sitesDefault: true, createdAt: 1 })

		const { result } = await run(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.wisp.place'] }), {
			waits: [10, 20, 40, 80],
		})

		expect(result?.leftBehind).toEqual([])
		expect(world.state.wispDomains.get('blog.wisp.place')).toMatchObject({ did: NEKO, siteRkey: 'blog' })
	})

	test('a domain that cannot follow stays with its owner, and the site still moves', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		// Its DNS names only ana, so wisp will not hand it to neko.
		world.state.customDomains.set('blog.example', {
			did: ANA,
			id: 'a1',
			siteRkey: 'blog',
			verified: true,
			createdAt: 1,
			lastCheckedAt: 1,
			txt: [ANA],
		})

		const { result, states } = await run(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.example'] }))

		expect(result?.leftBehind).toHaveLength(1)
		expect(result?.leftBehind[0]).toMatchObject({ domain: 'blog.example' })
		expect(result?.leftBehind[0]?.reason).toContain('TXT record')
		expect(states).toMatchObject({ 'domain:blog.example': 'failed', remove: 'done' })
		// Still ana's, mapped to nothing now that the site it served has gone; and no offer left dangling.
		expect(world.state.customDomains.get('blog.example')).toMatchObject({ did: ANA, siteRkey: null })
		expect(world.state.offers.size).toBe(0)
		expect(world.manifest(NEKO, 'blog')).toBeDefined()
		expect(world.manifest(ANA, 'blog')).toBeUndefined()
	})

	test('refuses a name the other account already uses, before anything is written or removed', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		await world.network.seedSite(NEKO, 'blog', Date.now() - DAY)
		const theirs = world.manifest(NEKO, 'blog')?.cid

		const { stopped, states } = await run(planFor(world, publicSite(ANA, 'blog')))

		expect(stopped).toBeInstanceOf(MoveStopped)
		expect(stopped).toMatchObject({ copied: false, message: 'a site with that name is already there' })
		expect(world.manifest(NEKO, 'blog')?.cid).toBe(theirs ?? '')
		expect(world.manifest(ANA, 'blog')).toBeDefined()
		expect(states.remove).toBe('todo')
	})

	test('replaces it when asked to, or lands under another name', async () => {
		const replacing = createWorld()
		await replacing.network.seedSite(ANA, 'blog', Date.now() - DAY, { files: 4 })
		await replacing.network.seedSite(NEKO, 'blog', Date.now() - DAY, { files: 2 })
		const cids = replacing.fileCids(ANA, 'blog')
		await run(planFor(replacing, publicSite(ANA, 'blog'), { replace: true }))
		expect(replacing.fileCids(NEKO, 'blog')).toEqual(cids)
		expect(replacing.manifest(ANA, 'blog')).toBeUndefined()

		const renaming = createWorld()
		await renaming.network.seedSite(ANA, 'blog', Date.now() - DAY)
		await renaming.network.seedSite(NEKO, 'blog', Date.now() - DAY)
		const { result } = await run(planFor(renaming, publicSite(ANA, 'blog'), { targetName: 'blog-2' }))
		expect(result?.written?.rkey).toBe('blog-2')
		expect(renaming.manifest(NEKO, 'blog-2')).toBeDefined()
		expect(renaming.manifest(NEKO, 'blog')).toBeDefined()
	})

	test('a PDS that refuses the files leaves the original exactly as it was', async () => {
		const world = createWorld({
			tamper: {
				[NEKO]: (pathname, pass) =>
					pathname.includes('uploadBlob')
						? Promise.resolve(Response.json({ error: 'InternalServerError' }, { status: 500 }))
						: pass(),
			},
		})
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		const before = world.manifest(ANA, 'blog')?.cid

		const { stopped, states } = await run(planFor(world, publicSite(ANA, 'blog')))

		expect(stopped).toMatchObject({ copied: false, line: 'copy' })
		expect(states).toMatchObject({ copy: 'failed', write: 'todo', remove: 'todo' })
		expect(world.manifest(ANA, 'blog')?.cid).toBe(before ?? '')
		expect(world.listed(ANA, 'blog')).toBe(true)
		expect(world.manifest(NEKO, 'blog')).toBeUndefined()
	})

	test('a copy that could not be removed from the sender says the site is in both accounts', async () => {
		const world = createWorld({
			tamper: {
				[ANA]: (pathname, pass) =>
					pathname.includes('deleteRecord')
						? Promise.resolve(Response.json({ error: 'InternalServerError' }, { status: 500 }))
						: pass(),
			},
		})
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)

		const { stopped, states } = await run(planFor(world, publicSite(ANA, 'blog')))

		expect(stopped).toMatchObject({ copied: true, line: 'remove' })
		expect(states).toMatchObject({ write: 'done', remove: 'failed' })
		expect(world.manifest(NEKO, 'blog')).toBeDefined()
		expect(world.manifest(ANA, 'blog')).toBeDefined()
	})

	test('a copy wisp never lists leaves the domain with its owner and no offer behind', async () => {
		const world = createWorld({ listingDelay: 5_000 })
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		world.state.wispDomains.set('blog.wisp.place', { did: ANA, siteRkey: 'blog', sitesDefault: true, createdAt: 1 })

		const { result } = await run(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.wisp.place'] }), {
			waits: [5, 5],
		})

		expect(result?.leftBehind.map((left) => left.domain)).toEqual(['blog.wisp.place'])
		expect(world.state.wispDomains.get('blog.wisp.place')?.did).toBe(ANA)
		expect(world.state.offers.size).toBe(0)
	})

	test('stopping while a domain waits for the copy withdraws its offer', async () => {
		const world = createWorld({ listingDelay: 5_000 })
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		world.state.wispDomains.set('blog.wisp.place', { did: ANA, siteRkey: 'blog', sitesDefault: true, createdAt: 1 })
		const controller = new AbortController()
		const offered = setInterval(() => {
			if (world.state.offers.size > 0) controller.abort()
		}, 2)

		const { stopped } = await run(planFor(world, publicSite(ANA, 'blog'), { domains: ['blog.wisp.place'] }), {
			signal: controller.signal,
			waits: [2_000],
		})
		clearInterval(offered)

		expect(stopped).toMatchObject({ copied: true, line: 'domain:blog.wisp.place' })
		expect(world.state.wispDomains.get('blog.wisp.place')?.did).toBe(ANA)
		expect(world.state.offers.size).toBe(0)
	})

	test('stopping before it starts changes nothing', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		const controller = new AbortController()
		controller.abort()

		const { stopped } = await run(planFor(world, publicSite(ANA, 'blog')), { signal: controller.signal })

		expect(stopped).toMatchObject({ copied: false, message: 'stopped' })
		expect(world.manifest(ANA, 'blog')).toBeDefined()
		expect(world.manifest(NEKO, 'blog')).toBeUndefined()
	})
})

describe('moving a private site', () => {
	test('changes who manages it at wisp; nothing is copied', async () => {
		const world = createWorld()
		world.state.privateSites.set('3mhk2', {
			did: ANA,
			name: 'report',
			fileCount: 9,
			totalBytes: 100,
			createdAt: 1,
			expiresAt: null,
			shareCount: 2,
		})

		const { result, states } = await run(planFor(world, privateSite(ANA, '3mhk2', 'report')))

		expect(world.state.privateSites.get('3mhk2')).toMatchObject({ did: NEKO, shareCount: 2 })
		expect(world.state.offers.size).toBe(0)
		expect(result).toEqual({ leftBehind: [] })
		expect(states).toEqual({ offer: 'done', accept: 'done' })
	})

	test('a site that is not theirs to give is refused at the offer', async () => {
		const world = createWorld()
		world.state.privateSites.set('3mhk2', {
			did: NEKO,
			name: 'report',
			fileCount: 9,
			totalBytes: 100,
			createdAt: 1,
			expiresAt: null,
			shareCount: 0,
		})

		const { stopped, states } = await run(planFor(world, privateSite(ANA, '3mhk2', 'report')))

		expect(stopped).toMatchObject({ line: 'offer', copied: false })
		expect(states).toEqual({ offer: 'failed', accept: 'todo' })
		expect(world.state.privateSites.get('3mhk2')?.did).toBe(NEKO)
	})
})
