import type { Did } from '@atcute/lexicons'
import { type PublicSite, publicSiteKey, type Site, type SiteAddress } from '../model/sites'

/**
 * A deploy, move or delete the dashboard just made. The site list is built by the firehose service
 * once the PDS event reaches it, so for a few seconds wisp still answers with the list from before.
 */
export type SiteChange =
	| { kind: 'deleted'; did: Did; key: string; name: string }
	| {
			kind: 'written'
			did: Did
			rkey: string
			cid: string
			at: number
			as: 'deploying' | 'moving'
			address?: SiteAddress
	  }

type WrittenChange = Extract<SiteChange, { kind: 'written' }>

export const changedSiteName = (change: SiteChange) => (change.kind === 'deleted' ? change.name : change.rkey)

/** Whether a list from wisp already shows the change. */
const landed = (sites: readonly Site[], change: SiteChange): boolean =>
	change.kind === 'deleted'
		? !sites.some((site) => site.key === change.key)
		: sites.some((site) => site.kind === 'public' && site.rkey === change.rkey && site.recordCid === change.cid)

/** The written site as it will be listed, keeping what the list already knew about it. */
const settlingSite = (change: WrittenChange, listed?: PublicSite): PublicSite => ({
	kind: 'public',
	key: publicSiteKey(change.did, change.rkey),
	did: change.did,
	rkey: change.rkey,
	name: change.rkey,
	createdAt: change.at,
	domains: [],
	// A new site has no listing yet, so it shows the address the upload chose; a listed one keeps its own.
	...(change.address ? { address: change.address } : {}),
	...listed,
	updatedAt: change.at,
	recordCid: undefined,
	settling: change.as,
})

const withChange = (sites: readonly Site[], change: SiteChange): Site[] => {
	if (landed(sites, change)) return [...sites]
	if (change.kind === 'deleted') return sites.filter((site) => site.key !== change.key)
	const key = publicSiteKey(change.did, change.rkey)
	const listed = sites.find((site): site is PublicSite => site.key === key && site.kind === 'public')
	return [settlingSite(change, listed), ...sites.filter((site) => site.key !== key)]
}

/** One account's list as the dashboard knows it to be, and the changes wisp's list does not show yet. */
export const overlayChanges = (server: readonly Site[], changes: readonly SiteChange[]) => ({
	sites: changes.reduce(withChange, [...server]),
	waiting: changes.filter((change) => !landed(server, change)),
})

/**
 * Pauses between refetches while a change is on its way: 60 s in all, then the list is left to
 * wisp. The firehose has been seen taking 43 s to list a deploy, so the tail keeps checking every 8 s.
 */
export const SETTLE_DELAYS_MS: readonly number[] = [1000, 2000, 3000, 4000, 5000, 6000, 7000, 8000, 8000, 8000, 8000]

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms))

/** Checks again after each delay until `settled` holds; false once the delays run out. */
export async function waitUntilSettled(
	settled: () => Promise<boolean>,
	delays: readonly number[] = SETTLE_DELAYS_MS,
): Promise<boolean> {
	for (const delay of delays) {
		await sleep(delay)
		if (await settled()) return true
	}
	return false
}
