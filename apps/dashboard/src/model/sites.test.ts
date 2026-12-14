import { describe, expect, test } from 'bun:test'
import { isPreviewSite, newestFirst, siteAddress, siteStatus, toPrivateSite, toPublicSite } from './sites'

const DID = 'did:plc:ana'
const SITES_HOST = 'sites.wisp.place'
const summary = {
	siteRkey: 'blog',
	domains: [],
	createdAt: '2026-10-01T00:00:00.000Z',
	updatedAt: '2026-10-02T00:00:00.000Z',
}

describe('sites', () => {
	test('a site is keyed by whose it is, so two accounts can each have a `blog`', () => {
		const mine = toPublicSite(DID, summary)
		const theirs = toPublicSite('did:plc:neko', summary)
		expect(mine.key).not.toBe(theirs.key)
		expect(mine).toMatchObject({ did: DID, rkey: 'blog', name: 'blog', createdAt: Date.parse(summary.createdAt) })
	})

	test('prefers a custom domain for the visible address, then a wisp one', () => {
		const site = toPublicSite(DID, {
			...summary,
			domains: [
				{ domain: 'a.wisp.place', kind: 'wisp', status: 'verified', verified: true },
				{ domain: 'blog.example', kind: 'custom', status: 'verified', verified: true },
			],
		})
		expect(siteAddress(site, 'me.test', SITES_HOST)).toBe('blog.example')
		expect(siteAddress({ ...site, domains: [] }, 'me.test', SITES_HOST)).toBe('sites.wisp.place/me.test/blog')
	})

	test('a domain still waiting for dns is not where the site answers', () => {
		const site = toPublicSite(DID, {
			...summary,
			domains: [{ domain: 'soon.example', kind: 'custom', status: 'pendingVerification', verified: false }],
			address: {
				siteRkey: 'blog',
				domain: 'bunny.wisp.place',
				url: 'https://blog--bunny.sites.wisp.place/',
				pinned: false,
			},
		})
		expect(siteAddress(site, 'me.test', SITES_HOST)).toBe('blog--bunny.sites.wisp.place')
	})

	test('a subdomain address comes before the shared host but after a mapped domain', () => {
		const site = toPublicSite(DID, {
			...summary,
			address: {
				siteRkey: 'blog',
				domain: 'bunny.wisp.place',
				url: 'https://blog--bunny.sites.wisp.place/',
				pinned: false,
			},
		})
		expect(site.address).toEqual({ domain: 'bunny.wisp.place', text: 'blog--bunny.sites.wisp.place', pinned: false })
		expect(siteAddress(site, 'me.test', SITES_HOST)).toBe('blog--bunny.sites.wisp.place')
		expect(toPublicSite(DID, summary)).not.toHaveProperty('address')
	})

	test('status: a just-made change first, then a site the host could not fetch, then live', () => {
		const site = toPublicSite(DID, { ...summary, needsAttention: true })
		expect(siteStatus(site)).toEqual({ tone: 'warn', label: 'needs attention' })
		expect(siteStatus({ ...site, settling: 'deploying' })).toEqual({ tone: 'muted', label: 'deploying' })
		expect(siteStatus({ ...site, settling: 'moving' })).toEqual({ tone: 'muted', label: 'moving' })
		expect(siteStatus(toPublicSite(DID, summary))).toEqual({ tone: 'ok', label: 'live' })
	})

	test('private sites: expired wins over private, and the address is shown like any other', () => {
		const record = {
			siteId: '3mhk2',
			name: 'report',
			fileCount: 9,
			totalBytes: 100,
			createdAt: summary.createdAt,
			shareCount: 1,
			expired: false,
			url: 'https://3mhk2.private.wisp.place/',
		}
		const site = toPrivateSite(DID, record)
		expect(site).toMatchObject({ key: `private:${DID}:3mhk2`, expiresAt: null, address: '3mhk2.private.wisp.place' })
		expect(siteStatus(site)).toEqual({ tone: 'lock', label: 'private' })
		expect(siteStatus(toPrivateSite(DID, { ...record, expired: true }))).toEqual({ tone: 'warn', label: 'expired' })
	})

	test('pull-request previews are told apart by their name', () => {
		expect(isPreviewSite(toPublicSite(DID, { ...summary, siteRkey: 'pr-1a2b3c4' }))).toBe(true)
		expect(isPreviewSite(toPublicSite(DID, { ...summary, siteRkey: 'pr-notes' }))).toBe(false)
	})

	test('newest first, by when a site was made', () => {
		const older = toPublicSite(DID, summary)
		const newer = toPublicSite(DID, { ...summary, siteRkey: 'zine', createdAt: '2026-11-01T00:00:00.000Z' })
		expect([older, newer].sort(newestFirst).map((site) => site.rkey)).toEqual(['zine', 'blog'])
	})
})
