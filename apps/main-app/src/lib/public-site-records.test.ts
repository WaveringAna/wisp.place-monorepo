import { describe, expect, test } from 'bun:test'
import { listSiteRecords } from './pds-backfill'
import { PublicRepoUnavailableError, publicSiteRecordPages } from './public-site-records'

const DID = 'did:plc:abcdefghijklmnopqrstuvwx'
const PDS = 'https://pds.example.com'

const didDocument = (endpoint = PDS) =>
	Response.json({
		id: DID,
		service: [{ id: '#atproto_pds', type: 'AtprotoPersonalDataServer', serviceEndpoint: endpoint }],
	})

const record = (rkey: string, cid = `bafy${rkey}`, did = DID) => ({ uri: `at://${did}/place.wisp.fs/${rkey}`, cid })

describe('public site record listing', () => {
	test('resolves the PDS once, then pages listRecords by cursor', async () => {
		let resolutions = 0
		const urls: string[] = []
		const pages = [{ records: [record('blog'), record('docs')], cursor: 'page-2' }, { records: [record('notes')] }]
		const fetchPage = publicSiteRecordPages({
			identityGet: async () => {
				resolutions++
				return didDocument()
			},
			fetchJson: async (url, options) => {
				urls.push(url)
				expect(options).toEqual({ maxSize: 1024 * 1024, timeout: 10_000, allowLocalhost: true })
				return pages[urls.length - 1]
			},
		})

		expect(await listSiteRecords(DID, fetchPage)).toEqual([
			{ rkey: 'blog', cid: 'bafyblog' },
			{ rkey: 'docs', cid: 'bafydocs' },
			{ rkey: 'notes', cid: 'bafynotes' },
		])
		expect(resolutions).toBe(1)
		expect(urls).toEqual([
			`${PDS}/xrpc/com.atproto.repo.listRecords?repo=${encodeURIComponent(DID)}&collection=place.wisp.fs&limit=100`,
			`${PDS}/xrpc/com.atproto.repo.listRecords?repo=${encodeURIComponent(DID)}&collection=place.wisp.fs&limit=100&cursor=page-2`,
		])
	})

	test("keeps only the DID's own place.wisp.fs records with usable record keys", async () => {
		const fetchPage = publicSiteRecordPages({
			identityGet: async () => didDocument(),
			fetchJson: async () => ({
				records: [
					record('blog'),
					record('theirs', 'bafy', 'did:plc:someoneelse'),
					{ uri: `at://${DID}/place.wisp.settings/blog`, cid: 'bafy' },
					record('..'),
					record('a/b'),
				],
			}),
		})
		expect(await listSiteRecords(DID, fetchPage)).toEqual([{ rkey: 'blog', cid: 'bafyblog' }])
	})

	test('a DID without a usable PDS, a silent PDS and a malformed page all refuse', async () => {
		const cases = [
			{ identityGet: async () => new Response('nope', { status: 404 }), fetchJson: async () => ({ records: [] }) },
			// A DID document naming a loopback PDS is refused outside the development flags.
			{ identityGet: async () => didDocument('http://127.0.0.1:2583'), fetchJson: async () => ({ records: [] }) },
			{
				identityGet: async () => didDocument(),
				fetchJson: async () => {
					throw new Error('connect ECONNREFUSED')
				},
			},
			{ identityGet: async () => didDocument(), fetchJson: async () => ({ records: [{ uri: 1 }] }) },
		]
		for (const deps of cases) {
			await expect(listSiteRecords(DID, publicSiteRecordPages(deps))).rejects.toBeInstanceOf(PublicRepoUnavailableError)
		}
	})
})
