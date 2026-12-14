import { type QueryKey, useQueries } from '@tanstack/react-query'
import type { Account } from '../accounts/types'

/** One list drawn from several accounts, each of which loads and fails on its own. */
export interface Across<T> {
	/** What has arrived so far, from every account that has answered. */
	rows: T[]
	/** Nobody has answered yet: there is nothing to show but a skeleton. */
	isPending: boolean
	/** Everyone asked has answered or failed, so an empty list really is empty. */
	isSettled: boolean
	/** Accounts still on their way while others are already listed. */
	waiting: Account[]
	failed: { account: Account; error: Error }[]
}

export interface AccountQuery<D> {
	queryKey: QueryKey
	queryFn: () => Promise<D>
}

/**
 * Asks each account the same question and lays the answers end to end. An account that has to sign
 * in again is not asked at all; the pane says so above the lists instead.
 */
export function useAcross<D, T>(
	accounts: readonly Account[],
	queryFor: (account: Account) => AccountQuery<D>,
	rowsOf: (answer: D, account: Account) => readonly T[],
): Across<T> {
	const asked = accounts.filter((account) => account.status === 'ready')
	const results = useQueries({ queries: asked.map(queryFor) })
	const answered = asked.flatMap((account, index) => {
		const answer = results[index]?.data
		return answer === undefined ? [] : [{ account, answer }]
	})
	return {
		rows: answered.flatMap(({ account, answer }) => rowsOf(answer, account)),
		isPending: asked.length > 0 && answered.length === 0 && results.some((result) => result.isPending),
		isSettled: results.every((result) => !result.isPending),
		waiting: asked.filter((_, index) => results[index]?.isPending),
		failed: asked.flatMap((account, index) => {
			const error = results[index]?.error
			return error ? [{ account, error }] : []
		}),
	}
}
