import { describe, expect, test } from 'bun:test'
import { MARQUE_DNS_SETUP_SCOPES, TANGLED_PREVIEW_SETUP_SCOPES } from '@wispplace/constants/oauth-scopes'
import { grantedAddOns, isScopeAddOn, withAddOns } from './add-ons'

const BASE = 'atproto blob:*/* repo:place.wisp.fs'

describe('scope add-ons', () => {
	test("asks for an add-on's scopes on top of the usual ones, each once", () => {
		expect(withAddOns(BASE, [])).toBe(BASE)
		expect(withAddOns(BASE, ['ci', 'ci'])).toBe([BASE, ...TANGLED_PREVIEW_SETUP_SCOPES].join(' '))
		expect(withAddOns(BASE, ['ci', 'marque'])).toBe(
			[BASE, ...TANGLED_PREVIEW_SETUP_SCOPES, ...MARQUE_DNS_SETUP_SCOPES].join(' '),
		)
	})

	test('reads back from a granted scope exactly the add-ons it covers', () => {
		expect(grantedAddOns(BASE)).toEqual([])
		expect(grantedAddOns(withAddOns(BASE, ['ci']))).toEqual(['ci'])
		expect(grantedAddOns(withAddOns(BASE, ['marque', 'ci']))).toEqual(['ci', 'marque'])
	})

	test('half of an add-on is not the add-on', () => {
		expect(grantedAddOns(`${BASE} ${TANGLED_PREVIEW_SETUP_SCOPES[0]}`)).toEqual([])
	})

	test('an unknown scope grants nothing', () => {
		expect(grantedAddOns(undefined)).toEqual([])
	})

	test('only the known names are add-ons', () => {
		expect([isScopeAddOn('ci'), isScopeAddOn('marque'), isScopeAddOn('admin'), isScopeAddOn(null)]).toEqual([
			true,
			true,
			false,
			false,
		])
	})
})
