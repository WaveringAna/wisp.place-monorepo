import { describe, expect, test } from 'bun:test'
import { toPublicSite } from '../model/sites'
import { listsEverything } from './sites'

const DID = 'did:plc:ana'
const listed = (rkey: string, recordCid: string) => toPublicSite(DID, { siteRkey: rkey, domains: [], recordCid })

describe('whether wisp has to be asked to look at the PDS', () => {
	test('not when its list shows every record at the version the PDS holds', () => {
		expect(
			listsEverything(
				[listed('blog', 'c1'), listed('zine', 'c2')],
				[
					{ rkey: 'blog', cid: 'c1' },
					{ rkey: 'zine', cid: 'c2' },
				],
			),
		).toBe(true)
		expect(listsEverything([], [])).toBe(true)
	})

	test('when a site on the PDS is missing from the list', () => {
		expect(
			listsEverything(
				[listed('blog', 'c1')],
				[
					{ rkey: 'blog', cid: 'c1' },
					{ rkey: 'from-the-cli', cid: 'c7' },
				],
			),
		).toBe(false)
	})

	test('when the list shows an older version of a site', () => {
		expect(listsEverything([listed('blog', 'old')], [{ rkey: 'blog', cid: 'new' }])).toBe(false)
	})

	test('a site the list still shows after its record is gone is not a reason to ask', () => {
		expect(listsEverything([listed('blog', 'c1'), listed('deleted', 'c9')], [{ rkey: 'blog', cid: 'c1' }])).toBe(true)
	})
})
