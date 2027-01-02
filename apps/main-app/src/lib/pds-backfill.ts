import { Agent } from '@atproto/api'
import type { OAuthSession } from '@atproto/oauth-client-node'
import { takenDownAccounts } from '@wispplace/atproto-utils'
import {
	DEFAULT_REVALIDATE_STREAM,
	DELETED_SITE_RECORD_CID,
	enqueueSiteRevalidation,
	type RevalidateQueueClient,
} from '@wispplace/constants'
import { createLogger } from '@wispplace/observability'
import type { RedisClient, SQL } from 'bun'

const logger = createLogger('main-app:pds-backfill')

const PAGE_SIZE = 100
/** Enough for any real account; a runaway repo stops here instead of paging forever. */
const MAX_PAGES = 20
const STREAM = Bun.env.WISP_REVALIDATE_STREAM || DEFAULT_REVALIDATE_STREAM
const STREAM_MAX_LEN = Number(Bun.env.WISP_REVALIDATE_STREAM_MAXLEN) || 10_000
/** Signing in twice in a row should not queue the same sites twice. */
const DEDUPE_TTL_SECONDS = 600
export const PDS_BACKFILL_REASON = 'pds-backfill'

export interface SiteRecordRef {
	rkey: string
	cid: string
}

export interface CachedSite {
	recordCid: string
	coldSynced: boolean
}

/**
 * The sites the firehose has not materialized yet: records missing from
 * site_cache, cached at an older CID or as deleted, or still waiting for their
 * first full download (cold_synced = false, which includes rows seeded here).
 */
export const sitesToBackfill = (records: readonly SiteRecordRef[], cached: ReadonlyMap<string, CachedSite>) =>
	records.filter(({ rkey, cid }) => {
		const site = cached.get(rkey)
		return !site || site.recordCid === DELETED_SITE_RECORD_CID || site.recordCid !== cid || !site.coldSynced
	})

/** One page of `com.atproto.repo.listRecords` for place.wisp.fs, however it was fetched. */
export interface SiteRecordPage {
	records: ReadonlyArray<{ uri: string; cid: string }>
	cursor?: string
}

/** Fetches the page after `cursor` (the first page without one). */
export type SiteRecordPageFetcher = (did: string, cursor: string | undefined, limit: number) => Promise<SiteRecordPage>

const RECORD_KEY = /^[A-Za-z0-9._:~-]{1,512}$/

/** The rkey of `did`'s own place.wisp.fs record at `uri`; null for anything else a PDS might list. */
const siteRecordKey = (did: string, uri: string): string | null => {
	const prefix = `at://${did}/place.wisp.fs/`
	if (!uri.startsWith(prefix)) return null
	const rkey = uri.slice(prefix.length)
	return RECORD_KEY.test(rkey) && rkey !== '.' && rkey !== '..' ? rkey : null
}

/** Every place.wisp.fs record of `did`, page by page, bounded by MAX_PAGES. */
export const listSiteRecords = async (did: string, fetchPage: SiteRecordPageFetcher): Promise<SiteRecordRef[]> => {
	const records: SiteRecordRef[] = []
	let cursor: string | undefined
	for (let page = 0; page < MAX_PAGES; page++) {
		// Pages depend on the previous cursor, so they are fetched in order.
		const data = await fetchPage(did, cursor, PAGE_SIZE)
		for (const record of data.records) {
			const rkey = siteRecordKey(did, record.uri)
			if (rkey) records.push({ rkey, cid: record.cid })
		}
		cursor = data.cursor
		if (!cursor || data.records.length === 0) break
	}
	return records
}

/** Pages listed through the user's OAuth session, as the cookie dashboard does. */
export const oauthSiteRecordPages =
	(session: Pick<OAuthSession, 'fetchHandler'>): SiteRecordPageFetcher =>
	async (did, cursor, limit) => {
		const agent = new Agent((url, init) => session.fetchHandler(url, init))
		const { data } = await agent.com.atproto.repo.listRecords({ repo: did, collection: 'place.wisp.fs', limit, cursor })
		return data
	}

export interface BackfillResult {
	/** place.wisp.fs records found on the PDS. */
	found: number
	/** Sites handed to the firehose revalidation worker. */
	queued: number
}

/** What the backfill needs: site_cache on the primary, and the revalidation stream's Redis. */
export interface PdsBackfillDeps {
	db: SQL
	connectRedis: () => Promise<Pick<RedisClient, 'send'> | null>
	/** Whose takedowns to obey; null when they are off. */
	labelerDid: string | null
}

export const createPdsBackfill = ({ db, connectRedis, labelerDid }: PdsBackfillDeps) => {
	const cachedSites = async (did: string): Promise<Map<string, CachedSite>> => {
		const rows: { rkey: string; record_cid: string; cold_synced: boolean }[] =
			await db`SELECT rkey, record_cid, cold_synced FROM site_cache WHERE did = ${did}`
		return new Map(rows.map((row) => [row.rkey, { recordCid: row.record_cid, coldSynced: row.cold_synced }]))
	}

	/**
	 * Lists a site immediately, before the firehose has fetched any of its files.
	 * The row has no files and cold_synced = false, so the worker always does a
	 * full download; DO NOTHING keeps a row the firehose wrote first untouched.
	 */
	const seedSiteCache = async (did: string, sites: readonly SiteRecordRef[]): Promise<void> => {
		if (sites.length === 0) return
		const rows = sites.map(({ rkey, cid }) => ({ did, rkey, record_cid: cid, file_cids: {}, cold_synced: false }))
		await db`
			INSERT INTO site_cache ${db(rows, 'did', 'rkey', 'record_cid', 'file_cids', 'cold_synced')}
			ON CONFLICT (did, rkey) DO NOTHING
		`
	}

	/**
	 * Makes sure every site on the user's PDS is listed and cached. Missing sites
	 * get a placeholder site_cache row right away so the dashboard shows them; the
	 * firehose service's revalidation worker then downloads the files and fills in
	 * the row, as it does for every other site. A taken-down account's PDS is not asked.
	 */
	const backfillSites = async (did: string, fetchPage: SiteRecordPageFetcher): Promise<BackfillResult> => {
		if ((await takenDownAccounts(db, labelerDid)).includes(did)) return { found: 0, queued: 0 }
		const [records, cached] = await Promise.all([listSiteRecords(did, fetchPage), cachedSites(did)])
		const pending = sitesToBackfill(records, cached)
		if (pending.length === 0) return { found: records.length, queued: 0 }
		await seedSiteCache(
			did,
			pending.filter(({ rkey }) => !cached.has(rkey)),
		)

		const redis = await connectRedis()
		if (!redis) {
			logger.warn('[Backfill] REDIS_URL not set; cannot queue sites for the firehose worker', { did })
			return { found: records.length, queued: 0 }
		}
		const queue: RevalidateQueueClient = {
			eval: (script, keyCount, ...keysAndArgs) => redis.send('EVAL', [script, String(keyCount), ...keysAndArgs]),
		}

		const outcomes = await Promise.all(
			pending.map(({ rkey }) =>
				enqueueSiteRevalidation(queue, {
					stream: STREAM,
					maxLen: STREAM_MAX_LEN,
					dedupeTtlSeconds: DEDUPE_TTL_SECONDS,
					did,
					rkey,
					reason: PDS_BACKFILL_REASON,
				}),
			),
		)
		const queued = outcomes.filter((outcome) => outcome === 'enqueued' || outcome === 'deduped').length
		logger.info('[Backfill] Queued sites missing from site_cache', { did, found: records.length, queued })
		return { found: records.length, queued }
	}

	return backfillSites
}

/** The backfill over any record lister: the user's OAuth session, or their public repo. */
export type BackfillSites = ReturnType<typeof createPdsBackfill>

/** The cookie dashboard's backfill, listing through the user's OAuth session. */
export type BackfillSitesFromPds = (did: string, session: Pick<OAuthSession, 'fetchHandler'>) => Promise<BackfillResult>

export const backfillThroughSession =
	(backfill: BackfillSites): BackfillSitesFromPds =>
	(did, session) =>
		backfill(did, oauthSiteRecordPages(session))
