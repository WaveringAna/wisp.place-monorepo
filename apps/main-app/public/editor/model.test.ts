import { describe, expect, test } from 'bun:test'
import {
	addressChange,
	addressSuffix,
	buildScope,
	defaultClaim,
	domainMappingChanges,
	eventsFilter,
	fromSettingsDraft,
	isPreviewSite,
	labelOf,
	mappedDomainKeys,
	type ScopeDraft,
	scopePath,
	siteAddress,
	siteStatus,
	subdomainAddress,
	suffixForLabel,
	toPublicSite,
	toSettingsDraft,
	toWebhook,
} from './model'

describe('site settings', () => {
	test('reads the routing mode and cors origin from a stored record', () => {
		expect(
			toSettingsDraft({
				spaMode: 'app.html',
				cleanUrls: true,
				indexFiles: ['index.html', 'index.htm'],
				headers: [{ name: 'access-control-allow-origin', value: 'https://example.com' }],
			}),
		).toEqual({
			routing: 'spa',
			spaFile: 'app.html',
			notFoundFile: '404.html',
			indexFiles: 'index.html index.htm',
			cleanUrls: true,
			cors: true,
			corsOrigin: 'https://example.com',
		})
	})

	test('keeps headers the dashboard does not edit and swaps only the cors header', () => {
		const previous = {
			headers: [
				{ name: 'X-Frame-Options', value: 'DENY' },
				{ name: 'Access-Control-Allow-Origin', value: '*' },
				{ name: 'Cache-Control', value: 'no-store', path: '/api/*' },
			],
		}
		const draft = { ...toSettingsDraft(previous), corsOrigin: 'https://a.example' }
		expect(fromSettingsDraft(draft, previous).headers).toEqual([
			{ name: 'X-Frame-Options', value: 'DENY' },
			{ name: 'Cache-Control', value: 'no-store', path: '/api/*' },
			{ name: 'Access-Control-Allow-Origin', value: 'https://a.example' },
		])
		expect(fromSettingsDraft({ ...draft, cors: false }, previous).headers).toEqual([
			{ name: 'X-Frame-Options', value: 'DENY' },
			{ name: 'Cache-Control', value: 'no-store', path: '/api/*' },
		])
	})

	test('writes exactly one routing mode and always the required booleans', () => {
		const draft = toSettingsDraft({ spaMode: 'index.html', custom404: '404.html' })
		expect(fromSettingsDraft({ ...draft, routing: 'custom404', notFoundFile: ' oops.html ' }, {})).toEqual({
			directoryListing: false,
			cleanUrls: false,
			indexFiles: ['index.html'],
			custom404: 'oops.html',
		})
		expect(fromSettingsDraft({ ...draft, routing: 'directory' }, {})).toMatchObject({ directoryListing: true })
		expect(fromSettingsDraft({ ...draft, routing: 'directory' }, {})).not.toHaveProperty('spaMode')
	})

	test('splits index files on spaces or commas and never saves an empty list', () => {
		const draft = toSettingsDraft({})
		expect(fromSettingsDraft({ ...draft, indexFiles: 'a.html, b.html  c.html' }, {}).indexFiles).toEqual([
			'a.html',
			'b.html',
			'c.html',
		])
		expect(fromSettingsDraft({ ...draft, indexFiles: '  ' }, {}).indexFiles).toEqual(['index.html'])
	})
})

describe('domain mapping', () => {
	const wisp = [
		{ domain: 'a.wisp.place', rkey: 'blog', sitesDefault: true, sitesHost: 'a.sites.wisp.place' },
		{ domain: 'b.wisp.place', rkey: 'other', sitesDefault: false, sitesHost: 'b.sites.wisp.place' },
	]
	const custom = [
		{
			id: 'c1',
			domain: 'blog.example',
			did: 'did:x',
			rkey: 'blog',
			verified: true,
			last_verified_at: null,
			created_at: 0,
		},
	]

	test('finds the domains currently pointing at a site', () => {
		expect(mappedDomainKeys('blog', wisp, custom)).toEqual(new Set(['wisp:a.wisp.place', 'custom:c1']))
	})

	test('maps only what was added and releases only what was removed', () => {
		const current = mappedDomainKeys('blog', wisp, custom)
		expect(domainMappingChanges(current, new Set(['wisp:a.wisp.place', 'wisp:b.wisp.place']))).toEqual({
			map: ['wisp:b.wisp.place'],
			unmap: ['custom:c1'],
		})
	})
})

describe('sites', () => {
	test('prefers custom domains for the visible address', () => {
		const site = toPublicSite({
			did: 'did:x',
			rkey: 'blog',
			display_name: null,
			created_at: 1,
			updated_at: 2,
			domains: [
				{ type: 'wisp', domain: 'a.wisp.place' },
				{ type: 'custom', domain: 'blog.example' },
			],
		})
		expect(site.name).toBe('blog')
		expect(siteAddress(site, 'me.bsky.social')).toBe('blog.example')
		expect(siteAddress({ ...site, domains: [] }, 'me.bsky.social')).toBe('sites.wisp.place/me.bsky.social/blog')
	})

	test('a subdomain address comes before the shared host but after a mapped domain', () => {
		const record = { did: 'did:x', rkey: 'blog', display_name: null, created_at: 1, updated_at: 2 }
		const site = toPublicSite({
			...record,
			address: { domain: 'bunny.wisp.place', url: 'https://blog--bunny.sites.wisp.place/', pinned: false },
		})
		expect(site.address).toEqual({ domain: 'bunny.wisp.place', text: 'blog--bunny.sites.wisp.place', pinned: false })
		expect(siteAddress(site, 'me.bsky.social')).toBe('blog--bunny.sites.wisp.place')
		expect(siteAddress({ ...site, domains: [{ type: 'custom', domain: 'blog.example' }] }, 'me.bsky.social')).toBe(
			'blog.example',
		)
		const unclaimed = toPublicSite({ ...record, address: null })
		expect(unclaimed).not.toHaveProperty('address')
		expect(siteAddress(unclaimed, 'me.bsky.social')).toBe('sites.wisp.place/me.bsky.social/blog')
	})

	test('a site the host could not fetch shows needs attention until a redeploy is under way', () => {
		const record = { did: 'did:x', rkey: 'blog', display_name: null, created_at: 1, updated_at: 2 }
		const fenced = toPublicSite({ ...record, needs_attention: true })
		expect(fenced.needsAttention).toBe(true)
		expect(siteStatus(fenced)).toEqual({ tone: 'warn', label: 'needs attention' })
		expect(siteStatus({ ...fenced, deploying: true })).toEqual({ tone: 'muted', label: 'deploying' })
		expect(toPublicSite(record)).not.toHaveProperty('needsAttention')
		expect(siteStatus(toPublicSite(record))).toEqual({ tone: 'ok', label: 'live' })
	})
})

describe('subdomain addresses', () => {
	const claim = (domain: string, sitesDefault: boolean) => ({
		domain,
		rkey: null,
		sitesDefault,
		sitesHost: 'sites.wisp.place',
	})

	test('builds a new site address under a claim and names a claim not made yet', () => {
		expect(subdomainAddress(claim('bunny.wisp.place', true), 'garden-notes')).toBe(
			'garden-notes--bunny.sites.wisp.place',
		)
		expect(suffixForLabel('hopper')).toBe('--hopper.sites.wisp.place')
		expect(addressSuffix('bunny.wisp.place')).toBe('--bunny.sites.wisp.place')
		expect(labelOf('bunny.wisp.place')).toBe('bunny')
		expect(labelOf('localhost')).toBe('localhost')
	})

	test('the default is the claim marked so, else the first, else none', () => {
		const zines = claim('zines.wisp.place', true)
		expect(defaultClaim([claim('bunny.wisp.place', false), zines])).toBe(zines)
		expect(defaultClaim([claim('bunny.wisp.place', false)])?.domain).toBe('bunny.wisp.place')
		expect(defaultClaim([])).toBeUndefined()
	})

	test('picking the default follows it, picking another pins, and an unchanged pick sends nothing', () => {
		const bunny = 'bunny.wisp.place'
		const zines = 'zines.wisp.place'
		const following = { domain: bunny, pinned: false }
		const pinnedElsewhere = { domain: zines, pinned: true }
		expect(addressChange(following, bunny, bunny)).toBeUndefined()
		expect(addressChange(following, zines, bunny)).toBe(zines)
		expect(addressChange(pinnedElsewhere, bunny, bunny)).toBeNull()
		expect(addressChange(pinnedElsewhere, zines, bunny)).toBeUndefined()
		// Pinned to the claim that has since become the default: picking it unpins.
		expect(addressChange({ domain: bunny, pinned: true }, bunny, bunny)).toBeNull()
	})
})

describe('webhooks', () => {
	const draft: ScopeDraft = { did: 'did:plc:me', app: null, path: '', other: 'all', collection: '', rkey: '' }

	test('builds scopes for known apps and for each "other" level', () => {
		expect(buildScope(draft)).toBe('')
		expect(buildScope({ ...draft, app: 'bluesky', path: ' app.bsky.* ' })).toBe('at://did:plc:me/app.bsky.*')
		expect(buildScope({ ...draft, app: 'other' })).toBe('at://did:plc:me')
		expect(buildScope({ ...draft, app: 'other', other: 'collection' })).toBe('')
		expect(buildScope({ ...draft, app: 'other', other: 'collection', collection: 'a.b.c' })).toBe(
			'at://did:plc:me/a.b.c',
		)
		expect(buildScope({ ...draft, app: 'other', other: 'record', collection: 'a.b.c' })).toBe('')
		expect(buildScope({ ...draft, app: 'other', other: 'record', collection: 'a.b.c', rkey: '3k' })).toBe(
			'at://did:plc:me/a.b.c/3k',
		)
	})

	test('sends every event as the empty list the api reads as "all"', () => {
		expect(eventsFilter(['create', 'update', 'delete'])).toEqual([])
		expect(eventsFilter(['create'])).toEqual(['create'])
	})

	test('normalizes stored records with defaults', () => {
		expect(toWebhook({ uri: 'at://did:plc:me/place.wisp.v2.wh/3k1' })).toEqual({
			rkey: '3k1',
			url: '',
			scope: '',
			backlinks: false,
			backlinksOnly: false,
			events: [],
			enabled: true,
			secretId: undefined,
		})
		expect(scopePath('at://did:plc:me/app.bsky.feed.post')).toBe('app.bsky.feed.post')
		expect(scopePath('at://did:plc:me')).toBe('all records')
	})
})

describe('isPreviewSite', () => {
	const site = (rkey: string) =>
		toPublicSite({ did: 'did:plc:a', rkey, display_name: null, created_at: 0, updated_at: 0 })

	test('matches only pr-<sha7> sites', () => {
		expect(isPreviewSite(site('pr-47598b7'))).toBe(true)
		expect(
			['pr-47598b', 'pr-47598b7x', 'pr-ABCDEF1', 'blog', 'pr-review'].map((rkey) => isPreviewSite(site(rkey))),
		).toEqual([false, false, false, false, false])
	})
})
