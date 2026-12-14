import { describe, expect, test } from 'bun:test'
import {
	addressSuffix,
	defaultClaim,
	domainKey,
	labelOf,
	siteAddressUnder,
	suffixForLabel,
	toDomains,
	type WispDomain,
} from './domains'

const DID = 'did:plc:ana'

describe('domains', () => {
	test('splits what wisp lists into subdomains and custom domains, each knowing its owner', () => {
		const { wisp, custom } = toDomains(DID, 'wisp.place', [
			{
				domain: 'bunny.wisp.place',
				kind: 'wisp',
				status: 'verified',
				verified: true,
				siteRkey: 'blog',
				sitesDefault: true,
			},
			{
				domain: 'blog.example',
				kind: 'custom',
				status: 'pendingVerification',
				verified: false,
				challengeId: 'a1b2c3d4e5f60718',
				txtName: '_wisp.blog.example',
				txtValue: DID,
				cnameTarget: 'a1b2c3d4e5f60718.dns.wisp.place',
				warning: 'two TXT records found',
			},
		])
		expect(wisp).toEqual([{ kind: 'wisp', did: DID, domain: 'bunny.wisp.place', rkey: 'blog', sitesDefault: true }])
		expect(custom).toEqual([
			{
				kind: 'custom',
				did: DID,
				domain: 'blog.example',
				id: 'a1b2c3d4e5f60718',
				rkey: null,
				verified: false,
				txt: { name: '_wisp.blog.example', value: DID },
				cnameTarget: 'a1b2c3d4e5f60718.dns.wisp.place',
				warning: 'two TXT records found',
			},
		])
	})

	test('an older wisp that does not send the dns targets still gets the records to show', () => {
		const [domain] = toDomains(DID, 'wisp.place', [
			{ domain: 'blog.example', kind: 'custom', status: 'verified', verified: true, challengeId: 'abc' },
		]).custom
		expect(domain).toMatchObject({ txt: { name: '_wisp.blog.example', value: DID }, cnameTarget: 'abc.dns.wisp.place' })
	})

	test('two accounts can each be shown a row for the same name without the rows colliding', () => {
		expect(domainKey({ did: DID, domain: 'a.wisp.place' })).not.toBe(
			domainKey({ did: 'did:plc:neko', domain: 'a.wisp.place' }),
		)
	})

	test('the address a claim gives its sites', () => {
		expect(labelOf('bunny.wisp.place')).toBe('bunny')
		expect(suffixForLabel('bunny', 'sites.wisp.place')).toBe('--bunny.sites.wisp.place')
		expect(addressSuffix('bunny.wisp.place', 'sites.wisp.place')).toBe('--bunny.sites.wisp.place')
	})

	test('a site whose name cannot be a host label has no address under a claim', () => {
		const hosts = { baseHost: 'wisp.place', sitesHost: 'sites.wisp.place' }
		expect(siteAddressUnder('my-blog', 'bunny.wisp.place', hosts)).toBe('my-blog--bunny.sites.wisp.place')
		for (const rkey of ['MyBlog', 'my_blog', 'my.blog', 'a--b', 'x'.repeat(60)])
			expect(siteAddressUnder(rkey, 'bunny.wisp.place', hosts)).toBeNull()
	})

	test('sites follow the claim marked default, else the first listed, else nothing', () => {
		const claim = (domain: string, sitesDefault = false): WispDomain => ({
			kind: 'wisp',
			did: DID,
			domain,
			rkey: null,
			sitesDefault,
		})
		expect(defaultClaim([claim('a.wisp.place'), claim('b.wisp.place', true)])?.domain).toBe('b.wisp.place')
		expect(defaultClaim([claim('a.wisp.place'), claim('b.wisp.place')])?.domain).toBe('a.wisp.place')
		expect(defaultClaim([])).toBeUndefined()
	})
})
