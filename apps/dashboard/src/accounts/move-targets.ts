import type { Did } from '@atcute/lexicons'
import type { Account } from './types'

/** Who something of `from`'s could go to: the other accounts signed in here and able to act. */
export const moveTargets = (accounts: readonly Account[], from: Did): Account[] =>
	accounts.filter((account) => account.did !== from && account.status === 'ready')

/** What the button that starts a move says: the destination itself while there is only one. Null with nowhere to go. */
export function moveLabel(targets: readonly Account[]): string | null {
	const [only, ...more] = targets
	if (!only) return null
	return more.length > 0 ? 'to account…' : `to @${only.handle}`
}
