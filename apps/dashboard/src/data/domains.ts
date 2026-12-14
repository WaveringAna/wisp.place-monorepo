import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { type AccountDomains, toDomains } from '../model/domains'
import { useConfig, useServices } from '../services'
import { type Across, useAcross } from './across'
import { changedRecently, keys } from './query'

const fetchDomains = async ({ did, wisp }: AccountClients, baseHost: string): Promise<AccountDomains> => {
	const { domains } = await ok(
		wisp.get('place.wisp.v2.domain.getList', { params: { fresh: changedRecently(keys.domains(did)) } }),
	)
	return toDomains(did, baseHost, domains)
}

export const domainsQuery = (clients: AccountClients, baseHost: string) => ({
	queryKey: keys.domains(clients.did),
	queryFn: () => fetchDomains(clients, baseHost),
})

/** One account's domains, with the account they belong to. */
export type OwnedDomains = AccountDomains & { account: Account }

/** Each account's domains; an account has no entry until it has answered. */
export function useDomains(accounts: readonly Account[]): Across<OwnedDomains> {
	const { clients } = useServices()
	const { baseHost } = useConfig()
	return useAcross(
		accounts,
		(account) => domainsQuery(clients(account.did), baseHost),
		(domains: AccountDomains, account): OwnedDomains[] => [{ ...domains, account }],
	)
}

/** One account's share of a domains sheet: what it holds once it has answered, and how the asking went. */
export interface DomainGroup extends AccountDomains {
	account: Account
	state: 'loading' | 'failed' | 'ready'
	error?: Error
}

/** One group per account able to act, in the order given; an account that has not answered yet holds nothing. */
export const groupDomains = (
	accounts: readonly Account[],
	domains: Pick<Across<OwnedDomains>, 'rows' | 'failed'>,
): DomainGroup[] =>
	accounts
		.filter((account) => account.status === 'ready')
		.map((account) => {
			const owned = domains.rows.find((row) => row.account.did === account.did)
			const failure = domains.failed.find((failed) => failed.account.did === account.did)
			return {
				account,
				wisp: owned?.wisp ?? [],
				custom: owned?.custom ?? [],
				// Rows from an earlier answer stay listed through a refetch that fails.
				state: owned ? 'ready' : failure ? 'failed' : 'loading',
				...(failure && !owned ? { error: failure.error } : {}),
			}
		})
