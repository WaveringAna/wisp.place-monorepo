import type { Did } from '@atcute/lexicons'
import { createStore } from '../store'
import type { Account } from './types'

/** Whose things the pane lists: every signed-in account's, or one account's. */
export type Scope = 'all' | Did

const SCOPE_KEY = 'wisp-scope'
const ACTOR_KEY = 'wisp-acting-as'

const stored = (key: string): Did | null => {
	try {
		const value = localStorage.getItem(key)
		return value?.startsWith('did:') ? (value as Did) : null
	} catch {
		return null
	}
}

const store = (key: string, value: string) => {
	try {
		localStorage.setItem(key, value)
	} catch {
		// Without storage the choice lasts until the page is closed, which is still a choice.
	}
}

export const scopeStore = createStore<Scope>(stored(SCOPE_KEY) ?? 'all')

export const setScope = (scope: Scope) => {
	scopeStore.set(scope)
	store(SCOPE_KEY, scope)
}

/** An account can be shown on its own while it is signed in: one that has to sign in again has nothing to list. */
export const canScopeTo = (account: Account): boolean => account.status === 'ready'

/** The scope as it applies now: one that names an account that cannot be shown on its own means everyone. */
export const scopeAmong = (scope: Scope, accounts: readonly Account[]): Scope =>
	accounts.length > 1 && accounts.some((account) => account.did === scope && canScopeTo(account)) ? scope : 'all'

/** What the `a` key steps to: everyone, then each account in turn, then everyone again. */
export function nextScope(scope: Scope, accounts: readonly Account[]): Scope {
	const order: Scope[] = ['all', ...accounts.filter(canScopeTo).map((account) => account.did)]
	return order[(order.indexOf(scope) + 1) % order.length] ?? 'all'
}

/** The account a form last acted as, so the next form starts on it while the pane lists everyone. */
export const actorStore = createStore<Did | null>(stored(ACTOR_KEY))

export const setActor = (did: Did) => {
	actorStore.set(did)
	store(ACTOR_KEY, did)
}

/** Who a form acts as before anyone picks: the account in scope, else the last one used, else the first able to act. */
export function actorAmong(scope: Scope, last: Did | null, accounts: readonly Account[]): Account | undefined {
	const able = accounts.filter((account) => account.status === 'ready')
	return able.find((account) => account.did === scope) ?? able.find((account) => account.did === last) ?? able[0]
}
