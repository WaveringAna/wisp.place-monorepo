import { describe, expect, test } from 'bun:test'
import {
	type AccountAddresses,
	accountAddressesFromRows,
	canonicalAddressClaim,
	claimLabel,
	defaultAddressClaim,
	isAddressPinned,
	NO_ADDRESSES,
	parseSiteAddressHost,
	siteAddress,
	siteAddressHost,
	siteOriginHost,
} from './site-address'

const HOSTS = { baseHost: 'wisp.place', sharedSitesHost: 'sites.wisp.place' }

const claim = (domain: string, createdAt: number, sitesDefault = false) => ({ domain, createdAt, sitesDefault })

describe('canonicalAddressClaim', () => {
	const account: AccountAddresses = {
		claims: [claim('zines.wisp.place', 20), claim('bunny.wisp.place', 10)],
		pins: { docs: 'zines.wisp.place', gone: 'released.wisp.place' },
	}

	test('an account without claims has no address', () => {
		expect(canonicalAddressClaim(NO_ADDRESSES, 'blog')).toBeNull()
		expect(defaultAddressClaim(NO_ADDRESSES)).toBeNull()
	})

	test('a pinned site answers at its pin', () => {
		expect(canonicalAddressClaim(account, 'docs')).toBe('zines.wisp.place')
		expect(isAddressPinned(account, 'docs')).toBe(true)
	})

	test('without a default, unpinned sites take the oldest claim', () => {
		expect(canonicalAddressClaim(account, 'blog')).toBe('bunny.wisp.place')
		expect(isAddressPinned(account, 'blog')).toBe(false)
	})

	test('the default wins over age for unpinned sites only', () => {
		const withDefault = { ...account, claims: [claim('zines.wisp.place', 20, true), claim('bunny.wisp.place', 10)] }
		expect(canonicalAddressClaim(withDefault, 'blog')).toBe('zines.wisp.place')
		expect(canonicalAddressClaim({ ...withDefault, pins: { blog: 'bunny.wisp.place' } }, 'blog')).toBe(
			'bunny.wisp.place',
		)
	})

	test('a pin to a released claim falls back to the default', () => {
		expect(canonicalAddressClaim(account, 'gone')).toBe('bunny.wisp.place')
		expect(isAddressPinned(account, 'gone')).toBe(false)
	})

	test('equal ages fall back to the domain order', () => {
		const tied = { claims: [claim('b.wisp.place', 5), claim('a.wisp.place', 5)], pins: {} }
		expect(defaultAddressClaim(tied)).toBe('a.wisp.place')
	})

	test('an rkey named like an Object property is not a pin', () => {
		expect(canonicalAddressClaim(account, 'constructor')).toBe('bunny.wisp.place')
	})
})

describe('accountAddressesFromRows', () => {
	test('folds one row per pin into claims and pins', () => {
		const account = accountAddressesFromRows([
			{ domain: 'bunny.wisp.place', sites_default: true, created_at: '10', pinned_rkey: 'blog' },
			{ domain: 'bunny.wisp.place', sites_default: true, created_at: '10', pinned_rkey: 'docs' },
			{ domain: 'zines.wisp.place', sites_default: false, created_at: 20, pinned_rkey: null },
		])
		expect(account).toEqual({
			claims: [claim('bunny.wisp.place', 10, true), claim('zines.wisp.place', 20)],
			pins: { blog: 'bunny.wisp.place', docs: 'bunny.wisp.place' },
		})
	})
})

describe('hostnames', () => {
	test('a claim is one label under the base host', () => {
		expect(claimLabel('bunny.wisp.place', 'wisp.place')).toBe('bunny')
		expect(claimLabel('Bunny.Wisp.Place', 'wisp.place')).toBe('bunny')
		expect(claimLabel('a.b.wisp.place', 'wisp.place')).toBeNull()
		expect(claimLabel('bunny.example.com', 'wisp.place')).toBeNull()
	})

	test('a site address is the rkey and the claim label joined by --', () => {
		expect(parseSiteAddressHost('my-blog--bunny.sites.wisp.place', 'sites.wisp.place')).toEqual({
			rkey: 'my-blog',
			label: 'bunny',
		})
		expect(parseSiteAddressHost('bunny.sites.wisp.place', 'sites.wisp.place')).toBeNull()
		expect(parseSiteAddressHost('sites.wisp.place', 'sites.wisp.place')).toBeNull()
		expect(parseSiteAddressHost('a.blog--bunny.sites.wisp.place', 'sites.wisp.place')).toBeNull()
		expect(parseSiteAddressHost('-bad--bunny.sites.wisp.place', 'sites.wisp.place')).toBeNull()
		expect(parseSiteAddressHost('a---bunny.sites.wisp.place', 'sites.wisp.place')).toBeNull()
		expect(parseSiteAddressHost('my-blog--bunny.wisp.place', 'sites.wisp.place')).toBeNull()
	})

	test('addresses are built from the rkey and the claim', () => {
		expect(siteAddressHost('bunny.wisp.place', 'my-blog', HOSTS)).toBe('my-blog--bunny.sites.wisp.place')
		expect(siteAddress('bunny.wisp.place', 'my-blog', HOSTS)).toBe('my-blog--bunny.sites.wisp.place/')
		expect(siteAddress('bunny.example.com', 'my-blog', HOSTS)).toBeNull()
		expect(siteOriginHost('bunny.wisp.place', HOSTS)).toBe('sites.wisp.place')
	})

	test('an rkey or claim that does not fit one DNS label has no address', () => {
		expect(siteAddressHost('bunny.wisp.place', 'My.Blog', HOSTS)).toBeNull()
		expect(siteAddressHost('bunny.wisp.place', 'a_b', HOSTS)).toBeNull()
		expect(siteAddressHost('bunny.wisp.place', 'a'.repeat(60), HOSTS)).toBeNull()
		expect(siteAddressHost('bunny.wisp.place', '3abc2defg', HOSTS)).toBe('3abc2defg--bunny.sites.wisp.place')
	})
})
