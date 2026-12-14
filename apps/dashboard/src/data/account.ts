import type { Did } from '@atcute/lexicons'
import { queryOptions, useQueries } from '@tanstack/react-query'
import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { useServices } from '../services'
import { keys } from './query'

/** What an account may upload, in bytes and files. */
export interface UploadLimits {
	/** One public site, all files together. */
	siteBytes: number
	/** One file of a public site. */
	fileBytes: number
	fileCount: number
	/** One private site, all files together. */
	privateSiteBytes: number
	privateSiteFileCount: number
}

/** An account's standing with wisp and the limits that follow from it. */
export interface AccountStatus {
	supporter: boolean
	/** Most wisp subdomains it may hold; null when there is no limit. */
	wispSubdomains: number | null
	upload: UploadLimits
}

const fetchStatus = async ({ wisp }: AccountClients): Promise<AccountStatus> => {
	const { supporter, limits } = await ok(wisp.get('place.wisp.v2.account.getStatus'))
	const { wispSubdomains, ...upload } = limits
	return { supporter, wispSubdomains: wispSubdomains ?? null, upload }
}

export const statusQuery = (clients: AccountClients) =>
	// It changes when someone becomes a supporter, which a reload picks up soon enough.
	queryOptions({ queryKey: keys.status(clients.did), queryFn: () => fetchStatus(clients), staleTime: 10 * 60_000 })

/** Each signed-in account's standing, by DID; an account is missing until wisp has answered for it. */
export function useAccountStatuses(accounts: readonly Account[]): ReadonlyMap<Did, AccountStatus> {
	const { clients } = useServices()
	const asked = accounts.filter((account) => account.status === 'ready')
	return useQueries({
		queries: asked.map((account) => statusQuery(clients(account.did))),
		combine: (results) =>
			new Map(asked.flatMap((account, index) => (results[index]?.data ? [[account.did, results[index].data]] : []))),
	})
}
