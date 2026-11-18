import { describe, expect, test } from 'bun:test'
import { CacheManager } from './cache-manager'
import { createHostingDb, type HostingSql } from './db'

const DID = 'did:plc:bunnybunnybunnybunnybunn'

function addressDb(rows: object[]) {
	const asked: string[] = []
	const sql = (async (_strings: TemplateStringsArray, did: string) => {
		asked.push(did)
		return rows
	}) as unknown as HostingSql
	const cache = new CacheManager({
		domains: {},
		customDomains: {},
		settings: {},
		siteCache: {},
		supporters: {},
		siteAddresses: {},
	})
	return { asked, cache, ...createHostingDb({ sql, cache }) }
}

describe('getSiteAddresses', () => {
	test('folds claims and pins from one read, then answers from the cache', async () => {
		const { asked, getSiteAddresses } = addressDb([
			{ domain: 'bunny.wisp.place', sites_default: true, created_at: '20', pinned_rkey: null },
			{ domain: 'other.wisp.place', sites_default: false, created_at: '10', pinned_rkey: 'notes' },
			{ domain: 'other.wisp.place', sites_default: false, created_at: '10', pinned_rkey: 'docs' },
		])

		const expected = {
			claims: [
				{ domain: 'bunny.wisp.place', sitesDefault: true, createdAt: 20 },
				{ domain: 'other.wisp.place', sitesDefault: false, createdAt: 10 },
			],
			pins: { notes: 'other.wisp.place', docs: 'other.wisp.place' },
		}
		expect(await getSiteAddresses(DID)).toEqual(expected)
		expect(await getSiteAddresses(DID)).toEqual(expected)
		expect(asked).toEqual([DID])
	})

	test('an addresses invalidation makes the next lookup read again', async () => {
		const { asked, cache, getSiteAddresses } = addressDb([])

		expect(await getSiteAddresses(DID)).toEqual({ claims: [], pins: {} })
		cache.delete('siteAddresses', DID)
		await getSiteAddresses(DID)
		expect(asked).toEqual([DID, DID])
	})
})
