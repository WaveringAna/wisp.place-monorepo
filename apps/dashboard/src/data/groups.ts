import type { Account } from '../accounts/types'
import type { Across } from './across'

/** One account's share of a list drawn from several accounts. */
export interface Group<T> {
	account: Account
	rows: T[]
	state: 'loading' | 'failed' | 'ready'
	error?: Error
}

/** Splits a combined list back into one group per account, in the order the accounts signed in. */
export function groupByAccount<T extends { did: string }>(
	accounts: readonly Account[],
	across: Pick<Across<unknown>, 'waiting' | 'failed'>,
	rows: readonly T[],
): Group<T>[] {
	return accounts
		.filter((account) => account.status === 'ready')
		.map((account) => {
			const failure = across.failed.find((failed) => failed.account.did === account.did)
			return {
				account,
				rows: rows.filter((row) => row.did === account.did),
				state: failure ? 'failed' : across.waiting.some((waiting) => waiting.did === account.did) ? 'loading' : 'ready',
				...(failure ? { error: failure.error } : {}),
			}
		})
}
