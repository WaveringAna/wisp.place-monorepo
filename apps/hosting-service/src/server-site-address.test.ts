import { beforeEach, describe, expect, test } from 'bun:test'
import { type AccountAddresses, NO_ADDRESSES } from '@wispplace/constants'
import type { HostingNotFoundReason } from '@wispplace/observability'
import { createApp, resolveHostConfig } from './server'

// Bunny holds two claims: `bunny` is the default and `notes` is pinned to `other`.
const BUNNY = 'did:plc:bunnybunnybunnybunnybunn'
const BUNNY_ADDRESSES: AccountAddresses = {
	claims: [
		{ domain: 'other.wisp.place', sitesDefault: false, createdAt: 1 },
		{ domain: 'bunny.wisp.place', sitesDefault: true, createdAt: 2 },
	],
	pins: { notes: 'other.wisp.place' },
}
// Long's default claim is too long to hold the rkey `a-rather-long-site-name`; its other claim would fit.
const LONG = 'did:plc:longlonglonglonglonglong'
const LONG_LABEL = 'l'.repeat(45)
const LONG_ADDRESSES: AccountAddresses = {
	claims: [
		{ domain: `${LONG_LABEL}.wisp.place`, sitesDefault: true, createdAt: 1 },
		{ domain: 'short.wisp.place', sitesDefault: false, createdAt: 2 },
	],
	pins: {},
}
// Plain holds no claim, so their sites keep their shared-path address.
const PLAIN = 'did:plc:plainplainplainplainplai'
// Broken's address lookup fails, as it does before the read role may select site_addresses.
const BROKEN = 'did:plc:brokenbrokenbrokenbroken'

type Served = { via: 'address' | 'shared'; did: string; rkey: string; path: string; basePath?: string }
const served: Served[] = []
const addressLookups: string[] = []
const notFound: Array<{ reason: HostingNotFoundReason; host: string }> = []

const app = createApp({
	hosts: resolveHostConfig({ BASE_HOST: 'wisp.place', PRIVATE_HOST: 'priv.wisp.place' }),
	getWispDomain: async (domain) => {
		if (domain === 'bunny.wisp.place') return { did: BUNNY, rkey: 'blog' }
		if (domain === 'other.wisp.place') return { did: BUNNY, rkey: null }
		if (domain === 'broken.wisp.place') return { did: BROKEN, rkey: null }
		if (domain === 'short.wisp.place' || domain === `${LONG_LABEL}.wisp.place`) return { did: LONG, rkey: null }
		return null
	},
	getCustomDomain: async () => null,
	getCustomDomainByHash: async () => null,
	getSiteAddresses: async (did) => {
		addressLookups.push(did)
		if (did === BROKEN) throw Object.assign(new Error('permission denied for table site_addresses'), { code: '42501' })
		if (did === LONG) return LONG_ADDRESSES
		return did === BUNNY ? BUNNY_ADDRESSES : NO_ADDRESSES
	},
	serveFromCache: async () => new Response('unexpected'),
	serveFromCacheWithRewrite: async (did, rkey, path, basePath) => {
		served.push({ via: 'shared', did, rkey, path, basePath })
		return new Response('shared body', { headers: { 'Content-Type': 'text/html' } })
	},
	serveFromCacheAtAddress: async (did, rkey, path) => {
		served.push({ via: 'address', did, rkey, path })
		if (path === 'missing.css') return new Response('missing', { status: 404 })
		return new Response('address body', { headers: { 'Content-Type': 'text/html' } })
	},
	isTakenDown: () => false,
	metrics: { recordHostingResponse: () => {}, recordHostingNotFound: () => {} },
	notFoundLog: { record: (reason, host) => notFound.push({ reason, host }) },
})

beforeEach(() => {
	served.length = 0
	addressLookups.length = 0
	notFound.length = 0
})

describe('site addresses', () => {
	test("serves a site at its owner's canonical claim, with the path from the root", async () => {
		const response = await app.request('https://blog--bunny.sites.wisp.place/docs/page.html?x=1')
		expect(response.status).toBe(200)
		expect(await response.text()).toBe('address body')
		expect(served).toEqual([{ via: 'address', did: BUNNY, rkey: 'blog', path: 'docs/page.html' }])
	})

	test('serves a pinned site at the claim it is pinned to', async () => {
		const response = await app.request('https://notes--other.sites.wisp.place/')
		expect(response.status).toBe(200)
		expect(served).toEqual([{ via: 'address', did: BUNNY, rkey: 'notes', path: '' }])
	})

	test('a trailing slash reaches the site, as it does on a mapped domain', async () => {
		await app.request('https://blog--bunny.sites.wisp.place/docs/')
		await app.request('https://blog--bunny.sites.wisp.place/docs')
		expect(served.map((entry) => entry.path)).toEqual(['docs/', 'docs'])
	})

	test('a site its canonical claim cannot hold lives on the shared path, not under a shorter claim', async () => {
		const response = await app.request('https://a-rather-long-site-name--short.sites.wisp.place/docs/?x=1')
		expect(response.status).toBe(308)
		expect(response.headers.get('location')).toBe(`https://sites.wisp.place/${LONG}/a-rather-long-site-name/docs/?x=1`)
		expect(served).toEqual([])

		const shared = await app.request(`https://sites.wisp.place/${LONG}/a-rather-long-site-name/docs/`)
		expect(shared.status).toBe(200)
		expect(served.map((entry) => entry.via)).toEqual(['shared'])
	})

	test.each([
		[
			'https://blog--other.sites.wisp.place/docs/a b.html?x=1&y=2',
			'https://blog--bunny.sites.wisp.place/docs/a%20b.html?x=1&y=2',
		],
		['https://notes--bunny.sites.wisp.place/', 'https://notes--other.sites.wisp.place/'],
		['https://blog--other.sites.wisp.place/', 'https://blog--bunny.sites.wisp.place/'],
	])('%s, another claim of the owner, 308s to %s', async (url, location) => {
		const response = await app.request(url)
		expect(response.status).toBe(308)
		expect(response.headers.get('location')).toBe(location)
		expect(served).toEqual([])
	})

	test('a redirect keeps the port and takes the scheme the proxy saw', async () => {
		const proxied = await app.request('http://blog--other.sites.wisp.place:8080/?q=1', {
			headers: { 'x-forwarded-proto': 'https' },
		})
		expect(proxied.headers.get('location')).toBe('https://blog--bunny.sites.wisp.place:8080/?q=1')

		const plain = await app.request('http://blog--other.sites.wisp.place:8080/?q=1')
		expect(plain.headers.get('location')).toBe('http://blog--bunny.sites.wisp.place:8080/?q=1')
	})

	test('an unclaimed label is an unregistered subdomain, not some other account', async () => {
		const response = await app.request('https://blog--nobody.sites.wisp.place/')
		expect(response.status).toBe(404)
		expect(notFound).toEqual([{ reason: 'unregistered-subdomain', host: 'blog--nobody.sites.wisp.place' }])
		expect(addressLookups).toEqual([])
		expect(served).toEqual([])
	})

	test('the bare origin names no site', async () => {
		const response = await app.request('https://bunny.sites.wisp.place/')
		expect(response.status).toBe(404)
		expect(served).toEqual([])
	})

	test('an rkey that is not a DNS label is not an address', async () => {
		const response = await app.request('https://-bad--bunny.sites.wisp.place/')
		expect(response.status).toBe(404)
		expect(addressLookups).toEqual([])
	})

	test('a missing file is reported under the address', async () => {
		const response = await app.request('https://blog--bunny.sites.wisp.place/missing.css')
		expect(response.status).toBe(404)
		expect(notFound).toEqual([{ reason: 'file-not-found', host: 'blog--bunny.sites.wisp.place' }])
	})

	test('a failed address lookup is a 503, never a guess at the canonical address', async () => {
		const response = await app.request('https://site--broken.sites.wisp.place/')
		expect(response.status).toBe(503)
		expect(response.headers.get('cache-control')).toBe('no-store')
		expect(response.headers.get('location')).toBeNull()
		expect(served).toEqual([])
	})

	test('an address is one label, the rkey and the claim label joined by --', async () => {
		const response = await app.request('https://a.blog--bunny.sites.wisp.place/')
		expect(response.status).toBe(404)
		expect(addressLookups).toEqual([])
	})
})

describe('the shared sites host', () => {
	test.each([
		[`https://sites.wisp.place/${BUNNY}/blog/docs/a.html?x=1`, 'https://blog--bunny.sites.wisp.place/docs/a.html?x=1'],
		[`https://sites.wisp.place/${BUNNY}/notes/`, 'https://notes--other.sites.wisp.place/'],
		[`https://sites.wisp.place/${BUNNY}/blog`, 'https://blog--bunny.sites.wisp.place/'],
	])('%s 308s to the owner address %s', async (url, location) => {
		const response = await app.request(url)
		expect(response.status).toBe(308)
		expect(response.headers.get('location')).toBe(location)
		expect(served).toEqual([])
	})

	test('serves an owner without a claim exactly as before', async () => {
		const response = await app.request(`https://sites.wisp.place/${PLAIN}/site/page.html`)
		expect(response.status).toBe(200)
		expect(response.headers.get('location')).toBeNull()
		expect(served).toEqual([
			{ via: 'shared', did: PLAIN, rkey: 'site', path: 'page.html', basePath: `/${PLAIN}/site/` },
		])
	})

	test('falls back to serving as before when the address lookup fails', async () => {
		for (let attempt = 0; attempt < 2; attempt++) {
			const response = await app.request(`https://sites.wisp.place/${BROKEN}/site/`)
			expect(response.status).toBe(200)
			expect(response.headers.get('location')).toBeNull()
		}
		expect(addressLookups).toEqual([BROKEN, BROKEN])
		expect(served.map((entry) => entry.via)).toEqual(['shared', 'shared'])
	})
})
