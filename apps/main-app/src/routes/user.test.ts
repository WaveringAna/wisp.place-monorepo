import { afterEach, describe, expect, test } from 'bun:test'
import { type AccountAddresses, NO_ADDRESSES } from '@wispplace/constants'
import { signCookie } from 'elysia/utils'
import { logsDuring } from '../lib/collected-logs'
import { dashboardReadYourWritesCookie } from '../lib/read-your-writes'
import { createSiteAddresses } from '../lib/site-addresses'
import { clearSessionCache, SESSION_COOKIE_NAME } from '../lib/wisp-auth'
import { fakeDashboardReads } from './dashboard-reads-test-kit'
import { createUserRoutes } from './user'

const DID = 'did:web:example.com'
const COOKIE_SECRET = 'test-cookie-secret'
// The OAuth client is the boundary: requireAuth restores this DID's session from it.
const client = { restore: async (did: string) => ({ did }) }
const cookie = `${SESSION_COOKIE_NAME}=${await signCookie(DID, COOKIE_SECRET)}`

afterEach(() => {
	clearSessionCache()
	account = NO_ADDRESSES
})

// The pure half of the address service; `read` is the boundary each test sets.
const addresses = createSiteAddresses({
	sql: (() => {
		throw new Error('unexpected database call')
	}) as never,
	publishInvalidation: async () => {},
	hosts: { baseHost: 'wisp.place', sharedSitesHost: 'sites.wisp.place' },
	scheme: 'https',
})
let account: AccountAddresses = NO_ADDRESSES

// The firehose has fenced `just-deployed`; nothing else.
const mgets: string[][] = []
const userRouteDeps: Parameters<typeof createUserRoutes>[0] = {
	dashboardReads: fakeDashboardReads({
		getAccountAddresses: async () => account,
		getDomainsForDid: async () => ({ customDomains: [], wispDomains: [] }),
		getDomainsForSite: async () => [],
		getSitesWithDomainsForDid: async () => [
			{
				created_at: 1,
				did: DID,
				display_name: 'site-a',
				domains: [{ domain: 'site-a.wisp.place', type: 'wisp' }],
				record_cid: 'bafy-site-a',
				rkey: 'site-a',
				updated_at: 1,
			},
		],
		getSupporterStatus: async () => true,
		getUserStatus: async () => ({ domain: null, sites: [] }),
	}),
	getDomainsForDid: async () => ({
		customDomains: [{ id: 'fresh', domain: 'just-added.example' }],
		wispDomains: [],
	}),
	getSitesWithDomainsForDid: async () => [
		{
			created_at: 2,
			did: DID,
			display_name: 'just-deployed',
			domains: [],
			record_cid: 'bafy-just-deployed',
			rkey: 'just-deployed',
			updated_at: 2,
		},
	],
	backfillSitesFromPds: async () => ({ found: 0, queued: 0 }),
	connectSiteFenceReader: async () => ({
		send: async (_command: string, keys: string[]) => {
			mgets.push(keys)
			return keys.map((key) => (key.endsWith('/just-deployed') ? '' : null))
		},
	}),
	siteAddresses: { ...addresses, read: async () => account },
}
const userRoutes = createUserRoutes(userRouteDeps)

const signedIn = (path: string): Request => new Request(`http://localhost${path}`, { headers: { cookie } })

const responseJson = async (response: Response): Promise<unknown> => response.json()

describe('user identity lookup transport', () => {
	test('uses the supplied identity fetcher rather than global fetch for /info', async () => {
		const requests: string[] = []
		const app = userRoutes(client as never, COOKIE_SECRET, async (url) => {
			requests.push(url)
			return new Response(JSON.stringify({ alsoKnownAs: ['at://alice.example'] }))
		})

		const response = await app.handle(signedIn('/api/user/info'))
		expect(response.status).toBe(200)
		expect(await responseJson(response)).toEqual({ did: DID, handle: 'alice.example', isSupporter: true })
		expect(requests).toEqual(['https://example.com/.well-known/did.json'])
	})

	test('serves each site with its domains so the list view needs one request', async () => {
		const app = userRoutes(client as never, COOKIE_SECRET, async () => new Response('{}'))

		const response = await app.handle(signedIn('/api/user/sites'))
		expect(response.status).toBe(200)
		expect(await responseJson(response)).toEqual({
			sites: [
				{
					created_at: 1,
					did: DID,
					display_name: 'site-a',
					domains: [{ domain: 'site-a.wisp.place', type: 'wisp' }],
					record_cid: 'bafy-site-a',
					rkey: 'site-a',
					updated_at: 1,
					address: null,
				},
			],
		})
	})

	test('returns an unknown handle without logging a raw identity error', async () => {
		const app = userRoutes(client as never, COOKIE_SECRET, async () => {
			throw new Error('https://token:secret@private.example')
		})

		const logs = await logsDuring('main-app', async () => {
			const response = await app.handle(signedIn('/api/user/info'))
			expect(await responseJson(response)).toEqual({ did: DID, handle: 'unknown', isSupporter: true })
		})
		expect(logs.map((entry) => entry.message)).toContain('[User] Returning info')
		expect(logs.some((entry) => JSON.stringify(entry).includes('token:secret'))).toBe(false)
		expect(logs.some((entry) => entry.level === 'error')).toBe(false)
	})
})

describe('domain list', () => {
	test('reads the primary when asked for a fresh list', async () => {
		const app = userRoutes(client as never, COOKIE_SECRET, async () => new Response('{}'))
		const list = async (path: string) =>
			(await responseJson(await app.handle(signedIn(path)))) as { customDomains: unknown[] }
		expect((await list('/api/user/domains')).customDomains).toEqual([])
		expect((await list('/api/user/domains?fresh=1')).customDomains).toEqual([
			{ id: 'fresh', domain: 'just-added.example' },
		])
	})
})

describe('site list', () => {
	test('reads the primary when asked for a fresh list', async () => {
		const app = userRoutes(client as never, COOKIE_SECRET, async () => new Response('{}'))
		const rkeys = async (path: string) =>
			((await responseJson(await app.handle(signedIn(path)))) as { sites: { rkey: string }[] }).sites.map(
				(site) => site.rkey,
			)
		expect(await rkeys('/api/user/sites')).toEqual(['site-a'])
		expect(await rkeys('/api/user/sites?fresh=1')).toEqual(['just-deployed'])
	})
})

describe('site attention', () => {
	test('flags a fenced site in one MGET, for the eventual and the fresh list', async () => {
		const app = userRoutes(client as never, COOKIE_SECRET, async () => new Response('{}'))
		const flags = async (path: string) =>
			(
				(await responseJson(await app.handle(signedIn(path)))) as {
					sites: { rkey: string; needs_attention?: boolean }[]
				}
			).sites.map(({ rkey, needs_attention }) => [rkey, needs_attention ?? false])
		mgets.length = 0
		expect(await flags('/api/user/sites')).toEqual([['site-a', false]])
		expect(await flags('/api/user/sites?fresh=1')).toEqual([['just-deployed', true]])
		expect(mgets).toEqual([
			['wisp:revalidate:quarantine:did%3Aweb%3Aexample.com/site-a'],
			['wisp:revalidate:quarantine:did%3Aweb%3Aexample.com/just-deployed'],
		])
	})
})

describe('site addresses', () => {
	const claims = {
		claims: [
			{ domain: 'bunny.wisp.place', sitesDefault: false, createdAt: 10 },
			{ domain: 'zines.wisp.place', sitesDefault: true, createdAt: 20 },
		],
		pins: { 'site-a': 'bunny.wisp.place' },
	}

	test('each site carries the address it answers at', async () => {
		account = claims
		const app = userRoutes(client as never, COOKIE_SECRET, async () => new Response('{}'))
		const body = (await responseJson(await app.handle(signedIn('/api/user/sites')))) as {
			sites: { rkey: string; address: unknown }[]
		}
		expect(body.sites.map(({ rkey, address }) => [rkey, address])).toEqual([
			['site-a', { domain: 'bunny.wisp.place', url: 'https://site-a--bunny.sites.wisp.place/', pinned: true }],
		])
		const fresh = (await responseJson(await app.handle(signedIn('/api/user/sites?fresh=1')))) as {
			sites: { address: unknown }[]
		}
		expect(fresh.sites[0]?.address).toEqual({
			domain: 'zines.wisp.place',
			url: 'https://just-deployed--zines.sites.wisp.place/',
			pinned: false,
		})
	})

	test('wisp domains say which one is the default and which origin they name', async () => {
		account = claims
		const app = createUserRoutes({
			...userRouteDeps,
			getDomainsForDid: async () => ({
				customDomains: [],
				wispDomains: [
					{ domain: 'bunny.wisp.place', rkey: 'site-a' },
					{ domain: 'zines.wisp.place', rkey: null },
				],
			}),
			siteAddresses: { ...addresses, read: async () => account },
		})(client as never, COOKIE_SECRET, async () => new Response('{}'))
		const body = (await responseJson(await app.handle(signedIn('/api/user/domains?fresh=1')))) as {
			wispDomains: unknown[]
		}
		expect(body.wispDomains).toEqual([
			{ domain: 'bunny.wisp.place', rkey: 'site-a', sitesDefault: false, sitesHost: 'sites.wisp.place' },
			{ domain: 'zines.wisp.place', rkey: null, sitesDefault: true, sitesHost: 'sites.wisp.place' },
		])
	})
})

describe('read-your-writes', () => {
	test("each request's reads are routed by the write position its browser carries", async () => {
		const dashboardReads = fakeDashboardReads({
			getSitesWithDomainsForDid: async () => [],
			getAccountAddresses: async () => account,
		})
		const app = createUserRoutes({ ...userRouteDeps, dashboardReads })(
			client as never,
			COOKIE_SECRET,
			async () => new Response('{}'),
		)
		const readYourWrites = dashboardReadYourWritesCookie(COOKIE_SECRET)
		const wrote = `${cookie}; ${readYourWrites.name}=${readYourWrites.valueFor(0x2a00n)}`
		const forged = `${cookie}; ${dashboardReadYourWritesCookie('another secret').name}=${dashboardReadYourWritesCookie('another secret').valueFor(0x2a00n)}`

		for (const header of [cookie, wrote, forged]) {
			const response = await app.handle(new Request('http://localhost/api/user/sites', { headers: { cookie: header } }))
			expect(response.status).toBe(200)
		}
		expect(dashboardReads.minLsns).toEqual([null, 0x2a00n, null])
	})

	test('a signed-in account whose session row the reads confirm is never restored', async () => {
		const restores: string[] = []
		const app = createUserRoutes(userRouteDeps)(
			{ restore: async (did: string) => restores.push(did) } as never,
			COOKIE_SECRET,
			async () => new Response('{}'),
		)
		expect((await app.handle(signedIn('/api/user/status'))).status).toBe(200)
		expect(restores).toEqual([])
	})
})
