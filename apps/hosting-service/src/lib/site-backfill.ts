/**
 * Backfill on first access: a site whose record the firehose never delivered.
 *
 * A relay can stop forwarding one PDS's commits, so a site published there has
 * no cached row however long anyone waits. A request for it used to queue a
 * repair blind, for any account and site name anyone typed. Here the edge asks
 * the owner's PDS first: a record that exists and validates gets the normal
 * revalidation repair (the firehose worker fetches and stores it, nothing else
 * writes), and a record the PDS does not have is a real 404, remembered for a
 * while so the next requests for it never leave the process.
 *
 * Probes are bounded: per account and per edge, by a timeout, and to one in
 * flight per site. When any bound refuses, the answer is `unknown` and the
 * caller keeps the old blind repair, so a busy edge is never worse off.
 */
import { getPdsForDid } from '@wispplace/atproto-utils'
import { parseWispTreeJson } from '@wispplace/lexicons/public-json'
import { validateRecord as validateFsRecord } from '@wispplace/lexicons/types/place/wisp/fs'
import { createLogger } from '@wispplace/observability'
import { isLocalhostFetchAllowed, safeFetch } from '@wispplace/safe-fetch'
import { CacheManager } from './cache-manager'
import { createRepairAllowance, type RepairAllowanceOptions } from './repair-allowance'

const logger = createLogger('hosting-service')

/**
 * What the owner's PDS says about one site record. `absent` covers every answer
 * the firehose worker would also refuse for good: no record, no repo, a
 * tombstoned DID or a record that fails validation. `unknown` is anything that
 * might pass on a retry.
 */
export type SiteRecordState = 'present' | 'absent' | 'unknown'

export type SiteRecordLookup = (did: string, rkey: string, signal: AbortSignal) => Promise<SiteRecordState>

/** The firehose's bound for one getRecord body; chunked subfs records reach ~112 KiB. */
const MAX_RECORD_RESPONSE_BYTES = 1024 * 1024

function isRetryableStatus(status: number): boolean {
	return status === 408 || status === 425 || status === 429 || status >= 500
}

async function readSiteRecordResponse(response: Response): Promise<SiteRecordState> {
	if (!response.ok) {
		void response.body?.cancel().catch(() => undefined)
		// The worker treats these as permanent too: RecordNotFound, RepoNotFound,
		// RepoTakendown and the rest are all HTTP 400, a gateway's miss is 404.
		return isRetryableStatus(response.status) ? 'unknown' : 'absent'
	}
	let body: { value?: unknown; cid?: unknown }
	try {
		body = (await response.json()) as { value?: unknown; cid?: unknown }
	} catch {
		return 'unknown'
	}
	if (typeof body?.cid !== 'string' || body.cid.length === 0) return 'absent'
	try {
		const record = parseWispTreeJson(body.value, 'place.wisp.fs')
		return validateFsRecord(record).success ? 'present' : 'absent'
	} catch {
		return 'absent'
	}
}

/**
 * Ask the PDS named by the DID document for `place.wisp.fs/{rkey}`, through the
 * same SSRF-pinned safe-fetch and PDS endpoint validation the firehose uses.
 */
export const lookupSiteRecordOnPds: SiteRecordLookup = async (did, rkey, signal) => {
	const allowLocalhost = isLocalhostFetchAllowed()
	let identityStatus = 0
	const pds = await getPdsForDid(
		did,
		async (url, options) => {
			const response = await safeFetch(url, {
				signal: options?.signal,
				byteBudget: options?.byteBudget,
				allowLocalhost,
			})
			identityStatus = response.status
			return response
		},
		allowLocalhost ? { allowLoopback: true } : undefined,
		{ signal },
	)
	if (!pds) {
		// PLC answers 404 for a DID it never saw and 410 for a tombstoned one.
		const missingDid = did.startsWith('did:plc:') && (identityStatus === 404 || identityStatus === 410)
		return missingDid ? 'absent' : 'unknown'
	}
	const query = new URLSearchParams({ repo: did, collection: 'place.wisp.fs', rkey })
	const response = await safeFetch(`${pds}/xrpc/com.atproto.repo.getRecord?${query.toString()}`, {
		maxSize: MAX_RECORD_RESPONSE_BYTES,
		signal,
		allowLocalhost,
	})
	return await readSiteRecordResponse(response)
}

export type SiteBackfillConfig = {
	/** Whole probe, DID document and record together. */
	timeoutMs: number
	/** How long a site the PDS does not have answers 404 without asking again. */
	absentTtlMs: number
	/** How long a site the PDS has skips the probe while its repair runs. */
	presentTtlMs: number
	perAccount: Omit<RepairAllowanceOptions, 'now'>
	perEdge: Omit<RepairAllowanceOptions, 'now' | 'maxClients'>
	maxRemembered: number
}

export const DEFAULT_SITE_BACKFILL_CONFIG: SiteBackfillConfig = {
	timeoutMs: 2_500,
	absentTtlMs: 5 * 60_000,
	presentTtlMs: 60_000,
	// An account publishing a handful of previews at once gets each of them probed.
	perAccount: { burst: 5, refillPerMinute: 10, maxClients: 10_000 },
	perEdge: { burst: 30, refillPerMinute: 120 },
	maxRemembered: 10_000,
}

function parseBoundedPositiveInt(value: string | undefined, fallback: number, maximum: number): number {
	if (!value) return fallback
	const parsed = Number(value)
	return Number.isSafeInteger(parsed) && parsed > 0 && parsed <= maximum ? parsed : fallback
}

/** The backfill settings, or null when WISP_BACKFILL_ON_ACCESS=off restores the blind repair. */
export function resolveSiteBackfillConfig(
	env: Readonly<Record<string, string | undefined>>,
): SiteBackfillConfig | null {
	if (env.WISP_BACKFILL_ON_ACCESS?.trim() === 'off') return null
	const defaults = DEFAULT_SITE_BACKFILL_CONFIG
	return {
		...defaults,
		timeoutMs: parseBoundedPositiveInt(env.WISP_BACKFILL_TIMEOUT_MS, defaults.timeoutMs, 30_000),
		absentTtlMs:
			parseBoundedPositiveInt(env.WISP_BACKFILL_ABSENT_TTL_SECONDS, defaults.absentTtlMs / 1000, 24 * 60 * 60) * 1000,
	}
}

export type SiteBackfillDeps = SiteBackfillConfig & {
	lookup: SiteRecordLookup
	/** Whether the labeler has taken this site or its account down; such sites are never probed. */
	isTakenDown: (did: string, rkey: string) => boolean
}

export function createSiteBackfill({ lookup, isTakenDown, ...config }: SiteBackfillDeps) {
	const answers = new CacheManager<'sites'>({ sites: { maxEntries: config.maxRemembered } })
	const accountProbes = createRepairAllowance(config.perAccount)
	const edgeProbes = createRepairAllowance({ ...config.perEdge, maxClients: 1 })

	async function probe(did: string, rkey: string): Promise<SiteRecordState> {
		// The account's bucket goes first, so one account cannot spend the edge's.
		if (!accountProbes.allow(did) || !edgeProbes.allow('edge')) {
			logger.info('[Backfill] Probe refused by rate limit', { did, rkey })
			return 'unknown'
		}
		const startedAt = performance.now()
		let state: SiteRecordState
		try {
			state = await lookup(did, rkey, AbortSignal.timeout(config.timeoutMs))
		} catch {
			state = 'unknown'
		}
		logger.info('[Backfill] Probed owner PDS for a site with no cached row', {
			did,
			rkey,
			state,
			durationMs: Math.round(performance.now() - startedAt),
		})
		return state
	}

	/** A remembered answer, without probing; taken-down sites are always `absent`. */
	function known(did: string, rkey: string): SiteRecordState | undefined {
		if (isTakenDown(did, rkey)) return 'absent'
		return answers.get<SiteRecordState>('sites', `${did}/${rkey}`)
	}

	/** Ask the owner's PDS, once at a time per site, and remember a definite answer. */
	function check(did: string, rkey: string): Promise<SiteRecordState> {
		const answer = known(did, rkey)
		if (answer) return Promise.resolve(answer)
		return answers.getOrFetch('sites', `${did}/${rkey}`, () => probe(did, rkey), {
			cacheIf: (state) => state !== 'unknown',
			ttl: (state) => (state === 'absent' ? config.absentTtlMs : config.presentTtlMs),
		})
	}

	return { known, check }
}

export type SiteBackfill = ReturnType<typeof createSiteBackfill>
