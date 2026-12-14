import { copySite, SiteRecordsError } from '@wispplace/site-records'
import { type AccountClients, ok } from '../api/clients'
import { errorText, isXrpcError } from '../api/errors'
import { siteRepoFor } from '../api/site-repo'
import type { PublicSite, Site } from '../model/sites'
import { deleteSite } from './delete-site'

/** Blobs in flight at once: enough to keep a small PDS busy without tripping its rate limit. */
const COPY_CONCURRENCY = 3

/**
 * How long to keep offering a domain to a site wisp has not listed yet. The copy is listed once
 * the firehose has delivered it, which has been seen to take 43 s.
 */
const SITE_LISTED_WAITS_MS: readonly number[] = [2000, 4000, 6000, 8000, 8000, 8000, 8000, 8000, 8000]

export interface MoveLine {
	id: string
	text: string
	state: 'todo' | 'doing' | 'done' | 'failed' | 'skipped'
	/** A count or a reason, shown dimmed after the text. */
	note?: string
}

export interface MovePlan {
	site: Site
	from: AccountClients
	to: AccountClients
	/** What the accounts are called in the log. */
	fromHandle: string
	toHandle: string
	/** The name a public site takes in the destination account. */
	targetName: string
	/** Overwrite a site of that name already in the destination. */
	replace: boolean
	/** Domains mapped to the site that go with it. The rest stay behind, mapped to nothing. */
	domains: readonly string[]
}

export interface MoveResult {
	/** The manifest written in the destination account; unset for a private site, which keeps its id. */
	written?: { rkey: string; cid: string }
	/** Domains that did not make it across, each with the reason, in the words wisp gave. */
	leftBehind: { domain: string; reason: string }[]
}

/** The lines a move will go through, so the log shows the whole road before the first step. */
export function moveLines({ site, fromHandle, toHandle, domains }: MovePlan): MoveLine[] {
	const todo = (id: string, text: string): MoveLine => ({ id, text, state: 'todo' })
	if (site.kind === 'private')
		return [todo('offer', `offering it to @${toHandle}`), todo('accept', `accepting it as @${toHandle}`)]
	return [
		todo('read', `reading it from @${fromHandle}'s pds`),
		todo('copy', `copying its files to @${toHandle}'s pds`),
		todo('write', `writing the site as @${toHandle}`),
		...domains.map((domain) => todo(`domain:${domain}`, `moving ${domain}`)),
		todo('remove', `removing it from @${fromHandle}`),
	]
}

type Report = (id: string, change: Partial<Omit<MoveLine, 'id'>>) => void

/** A move that stopped part-way, and which line it stopped on. */
export class MoveStopped extends Error {
	constructor(
		readonly line: string,
		/** True once the copy exists in the destination, so the site is in both accounts. */
		readonly copied: boolean,
		cause: unknown,
	) {
		super(reasonFor(cause), { cause })
		this.name = 'MoveStopped'
	}
}

const reasonFor = (error: unknown): string => {
	if (error instanceof SiteRecordsError) {
		if (error.kind === 'conflict') return 'a site with that name is already there'
		if (error.kind === 'not_found') return 'the site is no longer there'
		if (error.kind === 'too_large') return 'the other pds refused a file for its size'
		if (error.kind === 'aborted') return 'stopped'
		return error.cause ? errorText(error.cause) : 'the pds did not accept it'
	}
	return errorText(error)
}

const sleep = (ms: number, signal?: AbortSignal) =>
	new Promise<void>((resolve, reject) => {
		const timer = setTimeout(resolve, ms)
		signal?.addEventListener(
			'abort',
			() => {
				clearTimeout(timer)
				reject(signal.reason)
			},
			{ once: true },
		)
	})

/** Hands one domain from the sender to the recipient, pointed at the recipient's copy of the site. */
async function handOver(plan: MovePlan, domain: string, waits: readonly number[], signal?: AbortSignal): Promise<void> {
	const subject = { $type: 'place.wisp.v2.transfer.defs#domainSubject' as const, domain }
	await ok(plan.from.wisp.post('place.wisp.v2.transfer.offer', { input: { subject, recipient: plan.to.did }, signal }))
	try {
		for (const wait of [0, ...waits]) {
			if (wait) await sleep(wait, signal)
			try {
				await ok(
					plan.to.wisp.post('place.wisp.v2.transfer.accept', { input: { subject, siteRkey: plan.targetName }, signal }),
				)
				return
			} catch (error) {
				if (!isXrpcError(error, 'SiteNotReady')) throw error
			}
		}
		throw new Error(`wisp has not listed the copy yet, so ${domain} could not be pointed at it`)
	} catch (error) {
		// Refused, stopped or out of tries: the offer would otherwise sit there until it expires, with the
		// domain looking half-given. Not under `signal`, which may be what ended the wait.
		await ok(plan.from.wisp.post('place.wisp.v2.transfer.cancel', { input: { subject } })).catch(() => {})
		throw error
	}
}

async function movePublic(
	plan: MovePlan & { site: PublicSite },
	report: Report,
	signal: AbortSignal | undefined,
	waits: readonly number[],
): Promise<MoveResult> {
	let line = 'read'
	let copied = false
	const start = (id: string) => {
		line = id
		report(id, { state: 'doing' })
	}
	try {
		start('read')
		const written = await copySite({
			source: siteRepoFor(plan.from),
			destination: siteRepoFor(plan.to),
			siteName: plan.site.rkey,
			targetSiteName: plan.targetName,
			ifExists: plan.replace ? 'replace' : 'refuse',
			concurrency: COPY_CONCURRENCY,
			signal,
			onProgress: (progress) => {
				if (progress.type === 'blob') {
					if (progress.status !== 'started') report('copy', { note: `${progress.index + 1} / ${progress.total}` })
					return
				}
				if (progress.phase === 'transferring') {
					report('read', { state: 'done' })
					start('copy')
				} else if (progress.phase === 'writing') {
					report('read', { state: 'done' })
					report('copy', { state: 'done' })
					start('write')
				}
			},
		})
		report('read', { state: 'done' })
		report('copy', { state: 'done', note: `${written.blobsCopied + written.blobsReused} files` })
		report('write', { state: 'done' })
		copied = true

		const leftBehind: MoveResult['leftBehind'] = []
		for (const domain of plan.domains) {
			start(`domain:${domain}`)
			try {
				await handOver(plan, domain, waits, signal)
				report(line, { state: 'done' })
			} catch (error) {
				if (signal?.aborted) throw error
				// One domain refusing to move is not a reason to leave the site in two places.
				const reason = errorText(error)
				leftBehind.push({ domain, reason })
				report(line, { state: 'failed', note: reason })
			}
		}

		start('remove')
		await deleteSite(plan.from, plan.site)
		report('remove', { state: 'done' })
		return { written: { rkey: plan.targetName, cid: written.cid }, leftBehind }
	} catch (error) {
		const reason = reasonFor(error)
		report(line, { state: 'failed', note: reason })
		throw new MoveStopped(line, copied, error)
	}
}

async function movePrivate(
	plan: MovePlan & { site: Extract<Site, { kind: 'private' }> },
	report: Report,
	signal?: AbortSignal,
): Promise<MoveResult> {
	const subject = { $type: 'place.wisp.v2.transfer.defs#privateSiteSubject' as const, siteId: plan.site.siteId }
	let line = 'offer'
	try {
		report('offer', { state: 'doing' })
		await ok(
			plan.from.wisp.post('place.wisp.v2.transfer.offer', { input: { subject, recipient: plan.to.did }, signal }),
		)
		report('offer', { state: 'done' })
		line = 'accept'
		report('accept', { state: 'doing' })
		await ok(plan.to.wisp.post('place.wisp.v2.transfer.accept', { input: { subject }, signal }))
		report('accept', { state: 'done' })
		return { leftBehind: [] }
	} catch (error) {
		report(line, { state: 'failed', note: reasonFor(error) })
		if (line === 'accept')
			await ok(plan.from.wisp.post('place.wisp.v2.transfer.cancel', { input: { subject } })).catch(() => {})
		throw new MoveStopped(line, false, error)
	}
}

/**
 * Moves a site to another account signed in on this browser. A public site is records and blobs in
 * its owner's repository, so it is copied to the other PDS, its domains are handed over, and only
 * then is the original removed: at no point is there no copy. A private site lives with wisp and
 * simply changes owner. `listedWaits` is how long to keep trying to point a domain at a copy wisp
 * has not listed yet.
 */
export const moveSite = (
	plan: MovePlan,
	report: Report,
	signal?: AbortSignal,
	listedWaits: readonly number[] = SITE_LISTED_WAITS_MS,
): Promise<MoveResult> =>
	plan.site.kind === 'public'
		? movePublic({ ...plan, site: plan.site }, report, signal, listedWaits)
		: movePrivate({ ...plan, site: plan.site }, report, signal)
