import { getPdsForDid, type IdentityGetFetcher } from '@wispplace/atproto-utils'
import { safeFetchJson } from '@wispplace/safe-fetch'
import type { SiteRecordPage, SiteRecordPageFetcher } from './pds-backfill'

/** A listRecords page of 100 small records is a few KiB; anything near this is not a PDS answer. */
const MAX_PAGE_BYTES = 1024 * 1024
const PAGE_TIMEOUT_MS = 10_000

/** The caller's PDS could not be resolved, did not answer, or answered something that is not a page. */
export class PublicRepoUnavailableError extends Error {
	constructor(message: string) {
		super(message)
		this.name = 'PublicRepoUnavailableError'
	}
}

export interface PublicRepoDeps {
	/** Pinned, SSRF-safe identity fetcher: DID documents are user-controlled. */
	identityGet: IdentityGetFetcher
	/** SSRF-safe JSON GET for the PDS itself, which is just as user-controlled. */
	fetchJson: (url: string, options: { maxSize: number; timeout: number; allowLocalhost: boolean }) => Promise<unknown>
}

export const defaultPublicRepoFetchJson: PublicRepoDeps['fetchJson'] = (url, options) => safeFetchJson(url, options)

const isPage = (value: unknown): value is SiteRecordPage => {
	if (typeof value !== 'object' || value === null) return false
	const { records, cursor } = value as { records?: unknown; cursor?: unknown }
	return (
		Array.isArray(records) &&
		records.every(
			(record) =>
				typeof record === 'object' &&
				record !== null &&
				typeof (record as { uri?: unknown }).uri === 'string' &&
				typeof (record as { cid?: unknown }).cid === 'string',
		) &&
		(cursor === undefined || typeof cursor === 'string')
	)
}

/**
 * Lists a DID's place.wisp.fs records through its PDS's public, unauthenticated
 * listRecords, for callers that hold no session for the user (the XRPC router
 * only knows the caller's DID). Both the DID document and the PDS are reached
 * through SSRF-safe fetchers; loopback is allowed only under the explicit
 * development flags those fetchers check. One lister per request: it resolves
 * the PDS once and reuses it for every page.
 */
export const publicSiteRecordPages = ({ identityGet, fetchJson }: PublicRepoDeps): SiteRecordPageFetcher => {
	let endpoint: Promise<string> | undefined
	const pdsOf = (did: string): Promise<string> => {
		endpoint ??= getPdsForDid(did, identityGet, { allowLoopback: true }).then((found) => {
			if (!found) throw new PublicRepoUnavailableError('could not resolve your PDS from your DID document')
			return found
		})
		return endpoint
	}

	return async (did, cursor, limit) => {
		const pds = await pdsOf(did)
		const params = new URLSearchParams({ repo: did, collection: 'place.wisp.fs', limit: String(limit) })
		if (cursor) params.set('cursor', cursor)
		let page: unknown
		try {
			page = await fetchJson(`${pds}/xrpc/com.atproto.repo.listRecords?${params}`, {
				maxSize: MAX_PAGE_BYTES,
				timeout: PAGE_TIMEOUT_MS,
				allowLocalhost: true,
			})
		} catch {
			throw new PublicRepoUnavailableError('your PDS did not answer the record listing')
		}
		if (!isPage(page)) throw new PublicRepoUnavailableError('your PDS answered the record listing with something else')
		return page
	}
}
