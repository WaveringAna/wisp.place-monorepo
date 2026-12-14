import { describe, expect, test } from 'bun:test'
import { deleteSite } from './delete-site'
import { ANA, createWorld, NEKO, privateSite, publicSite } from './test-world'

const DAY = 86_400_000

describe('deleting a site', () => {
	test('wisp lets go of its domains, then its records leave the PDS', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)
		world.state.wispDomains.set('blog.wisp.place', { did: ANA, siteRkey: 'blog', sitesDefault: true, createdAt: 1 })

		await deleteSite(world.ana, publicSite(ANA, 'blog'))

		expect(world.manifest(ANA, 'blog')).toBeUndefined()
		expect(world.listed(ANA, 'blog')).toBe(false)
		// Released from the site, still claimed.
		expect(world.state.wispDomains.get('blog.wisp.place')).toMatchObject({ did: ANA, siteRkey: null })
	})

	test('a site wisp has not listed yet is deleted all the same', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'fresh', Date.now())
		world.state.siteCache.get(ANA)?.delete('fresh')

		await deleteSite(world.ana, publicSite(ANA, 'fresh'))

		expect(world.manifest(ANA, 'fresh')).toBeUndefined()
	})

	test('if wisp cannot be reached nothing is deleted, so the site is never half gone', async () => {
		const world = createWorld({
			tamper: {
				[ANA]: (pathname, pass) =>
					pathname.includes('place.wisp.v2.site.delete')
						? Promise.resolve(Response.json({ error: 'UpstreamFailure' }, { status: 502 }))
						: pass(),
			},
		})
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)

		await expect(deleteSite(world.ana, publicSite(ANA, 'blog'))).rejects.toMatchObject({ status: 502 })
		expect(world.manifest(ANA, 'blog')).toBeDefined()
	})

	test('only the account whose site it is can delete it', async () => {
		const world = createWorld()
		await world.network.seedSite(ANA, 'blog', Date.now() - DAY)

		// neko asks for its own (non-existent) `blog`: ana's is untouched.
		await deleteSite(world.neko, publicSite(NEKO, 'blog'))

		expect(world.manifest(ANA, 'blog')).toBeDefined()
	})

	test("a private site is wisp's to delete", async () => {
		const world = createWorld()
		world.state.privateSites.set('3mhk2', {
			did: ANA,
			name: 'report',
			fileCount: 9,
			totalBytes: 100,
			createdAt: 1,
			expiresAt: null,
			shareCount: 0,
		})

		await deleteSite(world.ana, privateSite(ANA, '3mhk2', 'report'))

		expect(world.state.privateSites.has('3mhk2')).toBe(false)
	})
})
