import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { computeCID } from '@wispplace/atproto-utils'
import { NO_ADDRESSES } from '@wispplace/constants'
import type { SiteCache } from '@wispplace/database'
import { casKey } from '@wispplace/fs-utils'
import { createApp, resolveHostConfig } from '../server'
import { createFileServing, defaultGzipOperations } from './file-serving'
import { createHtmlPrewarm } from './html-prewarm'
import { siteSubject } from './moderation'
import { createRepairAllowance } from './repair-allowance'
import { createSiteBackfill, DEFAULT_SITE_BACKFILL_CONFIG, lookupSiteRecordOnPds } from './site-backfill'
import {
	type FakePds,
	OWNER_DID,
	recordNotFound,
	SITE_RKEY,
	siteRecord,
	startFakePds,
	UNKNOWN_DID,
} from './site-backfill.fixture'

/**
 * A site published on a PDS whose commits never reached the firehose: no
 * `site_cache` row, but the owner's PDS has the record. The worker is played by
 * `runWorker`, which writes what the firehose writer would for a queued repair.
 */

const PAGE = '<!doctype html><title>release.software</title><p>preview</p>'
const PAGE_BYTES = new TextEncoder().encode(PAGE)
const PAGE_CID = computeCID(PAGE_BYTES)
const PAGE_KEY = casKey({ cid: PAGE_CID, path: 'index.html' })

const rows = new Map<string, SiteCache>()
const stored = new Map<string, Uint8Array>()
const queued: Array<{ did: string; rkey: string; reason: string }> = []
const takenDown = new Set<string>()
let pds: FakePds
let clientRepairs = createRepairAllowance({ burst: 1000, refillPerMinute: 1000, maxClients: 10 })

/** Materialize every queued storage-miss repair whose record the PDS has, as the firehose worker would. */
async function runWorker(): Promise<void> {
	for (const { did, rkey, reason } of queued.splice(0)) {
		if (!reason.startsWith('storage-miss')) continue
		const answer = await pds.respond(rkey)
		if (!answer.ok) continue
		stored.set(PAGE_KEY, PAGE_BYTES)
		rows.set(`${did}/${rkey}`, {
			did,
			rkey,
			record_cid: 'bafyrei-record',
			file_cids: { 'index.html': PAGE_CID },
			file_objects: { 'index.html': PAGE_KEY },
			cached_at: Date.now(),
			updated_at: Date.now(),
		})
	}
}

const storage = {
	async get(key: string) {
		return stored.get(key) ?? null
	},
	async getWithMetadata(key: string) {
		const data = stored.get(key)
		if (!data) return null
		return {
			data,
			metadata: {
				key,
				size: data.byteLength,
				createdAt: new Date(),
				lastAccessed: new Date(),
				accessCount: 0,
				compressed: false,
				checksum: 'checksum',
				customMetadata: { sourceCid: PAGE_CID, mimeType: 'text/html' },
			},
			source: 'cold' as const,
		}
	},
}

const isTakenDown = (did: string, rkey: string) => takenDown.has(did) || takenDown.has(siteSubject(did, rkey))

const backfill = () =>
	createSiteBackfill({
		...DEFAULT_SITE_BACKFILL_CONFIG,
		perAccount: { burst: 3, refillPerMinute: 1, maxClients: 100 },
		lookup: lookupSiteRecordOnPds,
		isTakenDown,
	})
let siteBackfill = backfill()

const serving = createFileServing({
	storage,
	addPublicSourceCidIfChecksumMatches: async () => true,
	evictPublicCacheKey: async () => {},
	getSiteCache: async (did, rkey) => rows.get(`${did}/${rkey}`) ?? null,
	getCachedSettings: async () => null,
	enqueueRevalidate: async (did, rkey, reason) => {
		queued.push({ did, rkey, reason })
		return { result: 'enqueued' }
	},
	recordStorageMiss: () => {},
	isSiteUpdating: () => false,
	triggerSiteHtmlHotCacheWarmup: createHtmlPrewarm({ storage }).trigger,
	gzipOperations: defaultGzipOperations,
	gzipProcessingConcurrency: 1,
	unknownSiteRepairs: { allow: (client) => clientRepairs.allow(client) },
	siteBackfill: {
		known: (did, rkey) => siteBackfill.known(did, rkey),
		check: (did, rkey) => siteBackfill.check(did, rkey),
	},
})

const app = createApp({
	hosts: resolveHostConfig({ BASE_HOST: 'wisp.place' }),
	getWispDomain: async (domain) => (domain === 'kart.wisp.place' ? { did: OWNER_DID, rkey: SITE_RKEY } : null),
	getCustomDomain: async (domain) => (domain === 'release.software' ? { did: OWNER_DID, rkey: SITE_RKEY } : null),
	getCustomDomainByHash: async () => null,
	serveFromCache: serving.serveFromCache,
	serveFromCacheWithRewrite: serving.serveFromCacheWithRewrite,
	serveFromCacheAtAddress: serving.serveFromCacheAtAddress,
	getSiteAddresses: async () => NO_ADDRESSES,
	isTakenDown,
	metrics: { recordHostingResponse: () => {}, recordHostingNotFound: () => {} },
	notFoundLog: { record: () => {} },
})

const storageMisses = () => queued.filter(({ reason }) => reason.startsWith('storage-miss'))

beforeAll(() => {
	pds = startFakePds()
})
afterAll(() => pds.stop())

beforeEach(() => {
	rows.clear()
	stored.clear()
	queued.length = 0
	takenDown.clear()
	pds.asked.length = 0
	pds.respond = (rkey) =>
		rkey === SITE_RKEY ? Response.json({ cid: 'bafyrei-record', value: siteRecord() }) : recordNotFound()
	siteBackfill = backfill()
	clientRepairs = createRepairAllowance({ burst: 1000, refillPerMinute: 1000, maxClients: 10 })
})

describe('backfill on first access', () => {
	test.each([
		`https://sites.wisp.place/${OWNER_DID}/${SITE_RKEY}/`,
		'https://kart.wisp.place/',
		'https://release.software/',
	])('%s: queues the site the PDS has, then serves it once the worker ran', async (url) => {
		const first = await app.request(url, { headers: { accept: 'text/html' } })
		expect(first.status).toBe(503)
		expect(first.headers.get('cache-control')).toContain('no-store')
		expect(storageMisses()).toEqual([{ did: OWNER_DID, rkey: SITE_RKEY, reason: 'storage-miss:backfill' }])
		expect(pds.asked).toEqual([SITE_RKEY])

		await runWorker()
		const second = await app.request(url, { headers: { accept: 'text/html' } })
		expect(second.status).toBe(200)
		expect(await second.text()).toContain('<p>preview</p>')
	})

	test('a site the PDS does not have is a 404, remembered without asking again', async () => {
		const url = `https://sites.wisp.place/${OWNER_DID}/pr-0000000/`
		for (let i = 0; i < 5; i++) {
			const response = await app.request(url)
			expect(response.status).toBe(404)
		}
		expect(pds.asked).toEqual(['pr-0000000'])
		expect(storageMisses()).toEqual([])
	})

	test('an account the PLC directory never saw is a 404 without any PDS request', async () => {
		const response = await app.request(`https://sites.wisp.place/${UNKNOWN_DID}/${SITE_RKEY}/`)
		expect(response.status).toBe(404)
		expect(pds.asked).toEqual([])
		expect(storageMisses()).toEqual([])
	})

	test.each([
		['the site', () => takenDown.add(siteSubject(OWNER_DID, SITE_RKEY))],
		['the account', () => takenDown.add(OWNER_DID)],
	])('never backfills a site when %s is taken down', async (_name, takeDown) => {
		takeDown()
		for (const url of [`https://sites.wisp.place/${OWNER_DID}/${SITE_RKEY}/`, 'https://kart.wisp.place/']) {
			expect((await app.request(url)).status).toBe(451)
		}
		// Reached directly, file serving still refuses to ask the PDS or queue a repair.
		expect((await serving.serveFromCache(OWNER_DID, SITE_RKEY, '')).status).toBe(404)
		expect(pds.asked).toEqual([])
		expect(queued).toEqual([])
	})

	test('past the account probe limit, a new site falls back to the unchecked repair', async () => {
		const rkeys = ['pr-1111111', 'pr-2222222', 'pr-3333333', 'pr-4444444', 'pr-5555555']
		pds.respond = (rkey) => Response.json({ cid: 'bafyrei-record', value: siteRecord(rkey) })
		for (const rkey of rkeys) {
			expect((await app.request(`https://sites.wisp.place/${OWNER_DID}/${rkey}/`)).status).toBe(503)
		}
		expect(pds.asked).toEqual(rkeys.slice(0, 3))
		expect(storageMisses().map(({ reason }) => reason)).toEqual([
			'storage-miss:backfill',
			'storage-miss:backfill',
			'storage-miss:backfill',
			'storage-miss:manifest',
			'storage-miss:manifest',
		])
	})

	test('a client past its repair allowance gets the 503 without a probe or a repair', async () => {
		clientRepairs = createRepairAllowance({ burst: 1, refillPerMinute: 1, maxClients: 10 })
		const url = `https://sites.wisp.place/${OWNER_DID}/${SITE_RKEY}/`
		expect((await app.request(url)).status).toBe(503)
		expect((await app.request(url)).status).toBe(503)
		expect(pds.asked).toEqual([SITE_RKEY])
		expect(storageMisses()).toHaveLength(1)
	})

	test('a PDS that errors keeps the unchecked repair, and is asked again next time', async () => {
		pds.respond = () => new Response('upstream down', { status: 502 })
		const url = `https://sites.wisp.place/${OWNER_DID}/${SITE_RKEY}/`
		expect((await app.request(url)).status).toBe(503)
		expect((await app.request(url)).status).toBe(503)
		expect(pds.asked).toEqual([SITE_RKEY, SITE_RKEY])
		expect(storageMisses().map(({ reason }) => reason)).toEqual(['storage-miss:manifest', 'storage-miss:manifest'])
	})
})
