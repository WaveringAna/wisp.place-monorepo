import type { Did } from '@atcute/lexicons'
import { type QueryClient, useQueries, useQueryClient } from '@tanstack/react-query'
import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { errorStatus } from '../api/errors'
import { newestFirst, type Site, toPrivateSite, toPublicSite } from '../model/sites'
import { useServices } from '../services'
import { notify } from '../store'
import { type Across, useAcross } from './across'
import { changedRecently, keys } from './query'
import { changedSiteName, overlayChanges, type SiteChange, waitUntilSettled } from './site-sync'

/** Deploys, moves and deletes made here that wisp's list does not show yet, per cache and account. */
const waitingChanges = new WeakMap<QueryClient, Map<Did, readonly SiteChange[]>>()

const waitingFor = (client: QueryClient, did: Did): readonly SiteChange[] => waitingChanges.get(client)?.get(did) ?? []

const setWaiting = (client: QueryClient, did: Did, changes: readonly SiteChange[]) => {
	const byAccount = waitingChanges.get(client) ?? new Map<Did, readonly SiteChange[]>()
	byAccount.set(did, changes)
	waitingChanges.set(client, byAccount)
}

/** Everything the account hosts: sites served to anyone, and private ones only it can open. */
async function fetchSites(client: QueryClient, { did, wisp }: AccountClients): Promise<Site[]> {
	const changes = waitingFor(client, did)
	// Private sites are an extra; a failure there must not hide the public list. While a change
	// is on its way the list is read from the primary, so replica lag cannot hold it up.
	const [publicSites, privateSites] = await Promise.all([
		ok(
			wisp.get('place.wisp.v2.site.getList', {
				params: { fresh: changes.length > 0 || changedRecently(keys.sites(did)) },
			}),
		),
		ok(wisp.get('place.wisp.v2.privateSite.list')).catch(() => ({ sites: [] })),
	])
	const server = [
		...publicSites.sites.map((site) => toPublicSite(did, site)),
		...privateSites.sites.map((site) => toPrivateSite(did, site)),
	]
	const { sites, waiting } = overlayChanges(server, changes)
	// Changes made while this request was out are kept for the next one.
	setWaiting(
		client,
		did,
		waitingFor(client, did).filter((change) => !changes.includes(change) || waiting.includes(change)),
	)
	return sites.sort(newestFirst)
}

export const sitesQuery = (client: QueryClient, clients: AccountClients) => ({
	queryKey: keys.sites(clients.did),
	queryFn: () => fetchSites(client, clients),
})

/** The sites of every account given, newest first, as one list. */
export function useSites(accounts: readonly Account[]): Across<Site> {
	const { clients } = useServices()
	const client = useQueryClient()
	const across = useAcross(
		accounts,
		(account) => sitesQuery(client, clients(account.did)),
		(sites: Site[]) => sites,
	)
	return { ...across, rows: [...across.rows].sort(newestFirst) }
}

/**
 * Shows a deploy, move or delete in the site list at once, then refetches on a short backoff until
 * wisp's list shows it too. If it has not after a minute the list goes back to what wisp says.
 */
export async function expectSiteChange(client: QueryClient, change: SiteChange): Promise<void> {
	const { did } = change
	const queryKey = keys.sites(did)
	setWaiting(client, did, [...waitingFor(client, did), change])
	// A refetch already in flight would land the list from before the change on top of it.
	await client.cancelQueries({ queryKey })
	client.setQueryData<Site[]>(queryKey, (sites) => sites && overlayChanges(sites, [change]).sites.sort(newestFirst))
	const settled = await waitUntilSettled(async () => {
		await client.refetchQueries({ queryKey, type: 'all' })
		return !waitingFor(client, did).includes(change)
	})
	if (settled) return
	setWaiting(
		client,
		did,
		waitingFor(client, did).filter((waiting) => waiting !== change),
	)
	await client.refetchQueries({ queryKey, type: 'all' })
	notify.ok(`the site list has not caught up with ${changedSiteName(change)} yet, refresh in a minute`)
}

/** Records a PDS lists per page, and how many pages of them are read: 2,000 sites is far past anyone's account. */
const RECORD_PAGE = 100
const RECORD_PAGES = 20

/** Every place.wisp.fs record the account's own PDS holds, as rkey and CID. */
async function listSiteRecords({ did, pds }: AccountClients): Promise<{ rkey: string; cid: string }[]> {
	const records: { rkey: string; cid: string }[] = []
	let cursor: string | undefined
	for (let page = 0; page < RECORD_PAGES; page++) {
		const answer = await ok(
			pds.get('com.atproto.repo.listRecords', {
				params: { repo: did, collection: 'place.wisp.fs', limit: RECORD_PAGE, ...(cursor ? { cursor } : {}) },
			}),
		)
		for (const record of answer.records) records.push({ rkey: record.uri.split('/').pop() ?? '', cid: record.cid })
		cursor = answer.cursor
		if (!cursor || answer.records.length === 0) break
	}
	return records
}

/** Whether wisp's list already shows every site record the PDS holds, at the version the PDS holds. */
export const listsEverything = (listed: readonly Site[], records: readonly { rkey: string; cid: string }[]): boolean =>
	records.every((record) =>
		listed.some((site) => site.kind === 'public' && site.rkey === record.rkey && site.recordCid === record.cid),
	)

/**
 * Once per account per page load: makes sure wisp lists the sites the account's PDS holds, such as
 * ones deployed from the CLI while wisp was not listening. The browser reads the PDS itself and
 * compares; only when something is missing is wisp asked to go and look (`site.sync`), which is the
 * one case where wisp's servers call the PDS for this. Sites wisp found are listed by the time it
 * answers, so that account's list refetches once.
 */
export function usePdsSync(accounts: readonly Account[]): { checking: boolean } {
	const { clients } = useServices()
	const client = useQueryClient()
	const results = useQueries({
		queries: accounts
			.filter((account) => account.status === 'ready')
			.map(({ did }) => ({
				queryKey: keys.pdsSync(did),
				queryFn: async () => {
					const [listed, records] = await Promise.all([
						// Wait for the list's shared refresh before comparing it with the PDS.
						client.fetchQuery(sitesQuery(client, clients(did))),
						listSiteRecords(clients(did)),
					])
					if (listsEverything(listed, records)) return { found: records.length, queued: 0 }
					const result = await ok(clients(did).wisp.post('place.wisp.v2.site.sync', { as: 'json' })).catch((error) => {
						// Synced moments ago (another tab, a reload): that sync is as good as this one.
						if (errorStatus(error) === 429) return { found: records.length, queued: 0 }
						throw error
					})
					if (result.queued > 0) await client.invalidateQueries({ queryKey: keys.sites(did) })
					return result
				},
				retry: false,
				staleTime: Number.POSITIVE_INFINITY,
			})),
	})
	return { checking: results.some((result) => result.isPending) }
}
