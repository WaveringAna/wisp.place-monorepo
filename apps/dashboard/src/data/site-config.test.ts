import { describe, expect, test } from 'bun:test'
import { ANA, createWorld, NEKO } from '../engines/test-world'
import { saveSiteConfig } from './site-config'

const SETTINGS = 'place.wisp.settings'

const world = () => {
	const made = createWorld()
	made.state.wispDomains.set('main.wisp.place', { did: ANA, siteRkey: null, sitesDefault: true, createdAt: 1 })
	made.state.wispDomains.set('zines.wisp.place', { did: ANA, siteRkey: 'old', sitesDefault: false, createdAt: 2 })
	return made
}

const settingsOf = (made: ReturnType<typeof world>, rkey: string) =>
	made.state.repos.get(ANA)?.get(SETTINGS)?.get(rkey)?.value

describe("saving a site's configuration", () => {
	test('points and releases domains, pins the address and writes the settings record', async () => {
		const made = world()
		await made.network.seedSite(ANA, 'zine', 1)
		await made.network.seedSite(ANA, 'old', 1)
		await saveSiteConfig(made.ana, {
			rkey: 'zine',
			map: ['zines.wisp.place'],
			unmap: [],
			settings: { directoryListing: false, cleanUrls: true, indexFiles: ['index.html'] },
			address: 'zines.wisp.place',
		})
		expect(made.state.wispDomains.get('zines.wisp.place')?.siteRkey).toBe('zine')
		expect(made.state.pins.get(ANA)?.get('zine')).toBe('zines.wisp.place')
		expect(settingsOf(made, 'zine')).toEqual({
			$type: SETTINGS,
			directoryListing: false,
			cleanUrls: true,
			indexFiles: ['index.html'],
		})

		await saveSiteConfig(made.ana, { rkey: 'zine', map: [], unmap: ['zines.wisp.place'], settings: {}, address: null })
		expect(made.state.wispDomains.get('zines.wisp.place')?.siteRkey).toBeNull()
		expect(made.state.pins.get(ANA)?.has('zine')).toBe(false)
	})

	test('an unchanged address is not asked for', async () => {
		const asked: string[] = []
		const watched = createWorld({
			tamper: {
				[ANA]: (pathname, pass) => {
					asked.push(pathname.split('?')[0]?.replace('/xrpc/', '') ?? '')
					return pass()
				},
			},
		})
		await watched.network.seedSite(ANA, 'zine', 1)
		await saveSiteConfig(watched.ana, { rkey: 'zine', map: [], unmap: [], settings: {}, address: undefined })
		expect(asked).toEqual(['com.atproto.repo.putRecord'])
	})

	test("a domain that is not this account's stops the save before the settings are written", async () => {
		const made = world()
		await made.network.seedSite(ANA, 'zine', 1)
		made.state.wispDomains.set('theirs.wisp.place', { did: NEKO, siteRkey: null, sitesDefault: true, createdAt: 3 })
		const failure = saveSiteConfig(made.ana, {
			rkey: 'zine',
			map: ['theirs.wisp.place'],
			unmap: [],
			settings: { cleanUrls: true },
			address: undefined,
		})
		await expect(failure).rejects.toThrow()
		expect(settingsOf(made, 'zine')).toBeUndefined()
		expect(made.state.wispDomains.get('theirs.wisp.place')?.siteRkey).toBeNull()
	})
})
