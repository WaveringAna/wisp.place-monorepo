import { describe, expect, test } from 'bun:test'
import type { CacheInvalidationMessage } from '@wispplace/constants'

// Runs only against a disposable local database, e.g.
// TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55432/wisp_main_app_test NODE_ENV=test bun test site-addresses.pg
const enabled = Boolean(process.env.TEST_DATABASE_URL)

const HOSTS = { baseHost: 'wisp.place', sharedSitesHost: 'sites.wisp.place' }

describe.skipIf(!enabled)('site addresses (postgres)', () => {
	const setup = async () => {
		const { db } = await import('./db')
		const { runDatabaseMigrations } = await import('./migrations')
		const { createSiteAddresses } = await import('./site-addresses')
		await runDatabaseMigrations(db)
		const published: CacheInvalidationMessage['did'][] = []
		const addresses = createSiteAddresses({
			sql: db,
			publishInvalidation: async (did) => {
				published.push(did)
			},
			hosts: HOSTS,
			scheme: 'https',
		})
		const did = `did:plc:addr${Date.now()}${Math.random().toString(36).slice(2, 8)}`
		const suffix = did.slice(-8)
		const claim = async (label: string, createdAt: number, owner = did) => {
			const domain = `${label}-${suffix}.wisp.place`
			await db`INSERT INTO domains (domain, did, rkey, created_at) VALUES (${domain}, ${owner}, NULL, ${createdAt})`
			return domain
		}
		return { db, addresses, did, claim, published }
	}

	test('pins, defaults and the oldest claim decide where a site lives', async () => {
		const { addresses, did, claim, published } = await setup()
		expect(addresses.addressOf(await addresses.read(did), 'blog')).toBeNull()

		const bunny = await claim('bunny', 10)
		const zines = await claim('zines', 20)
		expect(addresses.addressOf(await addresses.read(did), 'blog')?.domain).toBe(bunny)

		await addresses.setDefaultClaim(did, zines)
		expect(addresses.addressOf(await addresses.read(did), 'blog')?.domain).toBe(zines)

		// Pinning a site that the firehose has not cached yet is allowed.
		const pinned = await addresses.setSiteAddress(did, 'not-cached-yet', bunny)
		expect(pinned).toEqual({
			domain: bunny,
			url: `https://not-cached-yet--${bunny.replace('.wisp.place', '')}.sites.wisp.place/`,
			pinned: true,
		})
		expect((await addresses.setSiteAddress(did, 'not-cached-yet', null))?.domain).toBe(zines)
		expect(published.every((entry) => entry === did)).toBe(true)
		expect(published).toHaveLength(3)
	})

	test('only one claim is ever the default, and switching it moves the flag', async () => {
		const { db, addresses, did, claim } = await setup()
		const bunny = await claim('bunny', 10)
		const zines = await claim('zines', 20)
		await addresses.setDefaultClaim(did, bunny)
		await addresses.setDefaultClaim(did, zines)
		await addresses.setDefaultClaim(did, zines)
		const rows = await db`SELECT domain FROM domains WHERE did = ${did} AND sites_default`
		expect(rows.map((row: { domain: string }) => row.domain)).toEqual([zines])
	})

	test("another account's claim is refused, and releasing a claim drops its pins", async () => {
		const { db, addresses, did, claim } = await setup()
		const bunny = await claim('bunny', 10)
		const zines = await claim('zines', 20)
		const theirs = await claim('theirs', 5, `${did}-other`)

		await expect(addresses.setSiteAddress(did, 'blog', theirs)).rejects.toThrow('not_found')
		await expect(addresses.setDefaultClaim(did, theirs)).rejects.toThrow('not_found')
		await expect(addresses.setSiteAddress(did, 'blog', 'example.com')).rejects.toThrow('invalid_domain')

		await addresses.setSiteAddress(did, 'blog', zines)
		await db`DELETE FROM domains WHERE domain = ${zines}`
		expect(await db`SELECT 1 FROM site_addresses WHERE did = ${did}`).toHaveLength(0)
		expect(addresses.addressOf(await addresses.read(did), 'blog')?.domain).toBe(bunny)
	})

	test('a deleted site forgets its pin', async () => {
		const { db, addresses, did, claim, published } = await setup()
		const bunny = await claim('bunny', 10)
		await addresses.setSiteAddress(did, 'blog', bunny)
		published.length = 0
		await addresses.forgetSite(did, 'blog')
		await addresses.forgetSite(did, 'blog')
		expect(await db`SELECT 1 FROM site_addresses WHERE did = ${did}`).toHaveLength(0)
		expect(published).toEqual([did])
	})
})
