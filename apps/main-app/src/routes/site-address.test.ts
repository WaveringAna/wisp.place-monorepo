import { afterEach, describe, expect, test } from 'bun:test'
import { signCookie } from 'elysia/utils'
import { SiteAddressError } from '../lib/site-addresses'
import { clearSessionCache, SESSION_COOKIE_NAME } from '../lib/wisp-auth'
import { createDomainRoutes, type DomainRouteDeps } from './domain'
import { createSiteRoutes } from './site'

const DID = 'did:plc:owner'
const COOKIE_SECRET = 'test-cookie-secret'
const client = { restore: async (did: string) => ({ did }) }
const cookie = `${SESSION_COOKIE_NAME}=${await signCookie(DID, COOKIE_SECRET)}`

const pins: Array<[string, string, string | null]> = []
const defaults: Array<[string, string]> = []
const held = new Set(['bunny.wisp.place', 'zines.wisp.place'])

const claimFor = (domain: string) => {
	if (!domain.endsWith('.wisp.place')) throw new SiteAddressError('invalid_domain')
	if (!held.has(domain)) throw new SiteAddressError('not_found')
	return domain
}

const siteApp = createSiteRoutes({
	siteAddresses: {
		setSiteAddress: async (did, rkey, domain) => {
			if (domain !== null) claimFor(domain)
			pins.push([did, rkey, domain])
			const claim = domain ?? 'bunny.wisp.place'
			return {
				domain: claim,
				url: `https://${rkey}--${claim.replace('.wisp.place', '')}.sites.wisp.place/`,
				pinned: domain !== null,
			}
		},
		forgetSite: async () => {},
	},
})(client as never, COOKIE_SECRET)

const fail = async (): Promise<never> => {
	throw new Error('unexpected database call')
}
const domainApp = createDomainRoutes({
	...(Object.fromEntries(
		[
			'claimCustomDomain',
			'claimDomain',
			'deleteCustomDomain',
			'deleteWispDomain',
			'getCustomDomainById',
			'getCustomDomainInfo',
			'getDomainByDid',
			'hasCachedSite',
			'isDomainAvailable',
			'isDomainRegistered',
			'updateCustomDomainRkey',
			'updateCustomDomainVerification',
			'updateDomain',
			'updateWispDomainSite',
			'waitForSiteCache',
			'hasLivePrivateSite',
		].map((name) => [name, fail]),
	) as unknown as DomainRouteDeps),
	siteAddresses: {
		setDefaultClaim: async (did, domain) => {
			defaults.push([did, claimFor(domain)])
			return { domain, sitesHost: 'sites.wisp.place' }
		},
	},
	publishAddressesInvalidation: async () => {},
})(client as never, COOKIE_SECRET)

const post = (app: { handle: (r: Request) => Promise<Response> }, path: string, body: unknown) =>
	app.handle(
		new Request(`http://localhost${path}`, {
			method: 'POST',
			headers: { 'Content-Type': 'application/json', cookie },
			body: JSON.stringify(body),
		}),
	)

afterEach(() => {
	clearSessionCache()
	pins.length = 0
	defaults.length = 0
})

describe('POST /api/site/:rkey/address', () => {
	test('pins a site to one of the caller’s subdomains', async () => {
		const response = await post(siteApp, '/api/site/my-blog/address', { domain: 'zines.wisp.place' })
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({
			siteRkey: 'my-blog',
			address: { domain: 'zines.wisp.place', url: 'https://my-blog--zines.sites.wisp.place/', pinned: true },
		})
		expect(pins).toEqual([[DID, 'my-blog', 'zines.wisp.place']])
	})

	test('null lets the site follow the default again', async () => {
		const response = await post(siteApp, '/api/site/my-blog/address', { domain: null })
		expect(response.status).toBe(200)
		expect(pins).toEqual([[DID, 'my-blog', null]])
	})

	test('refuses someone else’s subdomain, a non-wisp domain and a malformed request', async () => {
		expect((await post(siteApp, '/api/site/my-blog/address', { domain: 'taken.wisp.place' })).status).toBe(404)
		expect((await post(siteApp, '/api/site/my-blog/address', { domain: 'example.com' })).status).toBe(400)
		expect((await post(siteApp, '/api/site/my-blog/address', {})).status).toBe(400)
		expect((await post(siteApp, '/api/site/..%2Fx/address', { domain: null })).status).toBe(400)
		expect(pins).toEqual([])
	})
})

describe('POST /api/domain/wisp/default', () => {
	test('makes one of the caller’s subdomains the default', async () => {
		const response = await post(domainApp, '/api/domain/wisp/default', { domain: 'zines.wisp.place' })
		expect(response.status).toBe(200)
		expect(await response.json()).toEqual({ domain: 'zines.wisp.place', sitesHost: 'sites.wisp.place' })
		expect(defaults).toEqual([[DID, 'zines.wisp.place']])
	})

	test('refuses a subdomain the caller does not hold', async () => {
		expect((await post(domainApp, '/api/domain/wisp/default', { domain: 'taken.wisp.place' })).status).toBe(404)
		expect((await post(domainApp, '/api/domain/wisp/default', {})).status).toBe(400)
		expect(defaults).toEqual([])
	})
})
