import { describe, expect, test } from 'bun:test'
import type { CustomDomain, WispDomain } from './domains'
import {
	addressChange,
	domainChoices,
	domainMappingChanges,
	fromSettingsDraft,
	mappedDomains,
	toSettingsDraft,
} from './site-config'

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

describe("a site's address", () => {
	test('picking the account default follows it again, and only if the site was pinned', () => {
		expect(addressChange({ domain: 'b.wisp.place', pinned: true }, 'a.wisp.place', 'a.wisp.place')).toBeNull()
		expect(addressChange({ domain: 'a.wisp.place', pinned: false }, 'a.wisp.place', 'a.wisp.place')).toBeUndefined()
	})

	test('picking another claim pins the site to it, once', () => {
		expect(addressChange({ domain: 'a.wisp.place', pinned: false }, 'b.wisp.place', 'a.wisp.place')).toBe(
			'b.wisp.place',
		)
		expect(addressChange({ domain: 'b.wisp.place', pinned: true }, 'b.wisp.place', 'a.wisp.place')).toBeUndefined()
	})

	test('a site pinned to the claim that is also the default keeps its pin when nothing is picked', () => {
		expect(addressChange({ domain: 'a.wisp.place', pinned: true }, 'a.wisp.place', 'a.wisp.place')).toBeUndefined()
	})
})

describe('domain mapping', () => {
	const did = 'did:plc:x'
	const wisp: WispDomain[] = [
		{ kind: 'wisp', did, domain: 'a.wisp.place', rkey: 'blog', sitesDefault: true },
		{ kind: 'wisp', did, domain: 'b.wisp.place', rkey: 'other', sitesDefault: false },
		{ kind: 'wisp', did, domain: 'c.wisp.place', rkey: null, sitesDefault: false },
	]
	const customDomain = (domain: string, rkey: string | null, verified: boolean): CustomDomain => ({
		kind: 'custom',
		did,
		domain,
		id: domain,
		rkey,
		verified,
		txt: { name: `_wisp.${domain}`, value: did },
		cnameTarget: `${domain}.dns.wisp.place`,
	})
	const custom = [customDomain('blog.example', 'blog', true), customDomain('pending.example', null, false)]

	test('finds the domains currently pointing at a site', () => {
		expect(mappedDomains('blog', wisp, custom)).toEqual(new Set(['a.wisp.place', 'blog.example']))
	})

	test('maps only what was added and releases only what was removed', () => {
		const current = mappedDomains('blog', wisp, custom)
		expect(domainMappingChanges(current, new Set(['a.wisp.place', 'b.wisp.place']))).toEqual({
			map: ['b.wisp.place'],
			unmap: ['blog.example'],
		})
	})

	test('offers claims and verified custom domains, and says which site one would be taken from', () => {
		expect(domainChoices('blog', wisp, custom)).toEqual([
			{ domain: 'a.wisp.place', kind: 'wisp', elsewhere: null },
			{ domain: 'b.wisp.place', kind: 'wisp', elsewhere: 'other' },
			{ domain: 'c.wisp.place', kind: 'wisp', elsewhere: null },
			{ domain: 'blog.example', kind: 'custom', elsewhere: null },
		])
	})
})
