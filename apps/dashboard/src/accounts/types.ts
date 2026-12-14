import type { FetchHandler } from '@atcute/client'
import type { Did } from '@atcute/lexicons'
import type { Store } from '../store'
import type { ScopeAddOn } from './add-ons'

export interface Account {
	did: Did
	/** `alice.example.com`. While it is still unknown, the DID stands in. */
	handle: string
	displayName?: string
	/** A picture to show for the account, if it has one. */
	avatar?: string
	/** Origin of the server that holds the account's data, `https://pds.example.com`. */
	pds: string
	/** `expired`: its sign-in ran out or was revoked; it has to sign in again before it can do anything. */
	status: 'ready' | 'expired'
}

export interface SignInOptions {
	/** Where in the dashboard to land afterwards. */
	returnTo?: string
	/** Open the server's sign-up page instead of its sign-in. */
	create?: boolean
	/** Ask the server to go straight to this outside sign-in; a server that does not know it shows its own page. */
	sso?: 'github'
	/** Also ask for this add-on, and again for the ones the account already holds: a new grant replaces the old. */
	addOn?: ScopeAddOn
}

/**
 * Every account signed in on this browser, and the only way the dashboard reaches the network as
 * one of them. Production backs this with OAuth sessions kept in the browser; tests and the demo
 * build back it with an in-memory network.
 */
export interface Sessions {
	/** Signed-in accounts, in the order they were added. */
	accounts: Pick<Store<readonly Account[]>, 'get' | 'subscribe'>
	/** False until stored sign-ins have been read, so a signed-in person is never shown the sign-in screen first. */
	ready: Pick<Store<boolean>, 'get' | 'subscribe'>
	/**
	 * Requests to the account's own server, signed as it. A request that finds the sign-in dead marks
	 * the account `expired` and fails with {@link SessionExpiredError}.
	 */
	handlerFor(did: Did): FetchHandler
	/** Leaves for the account's server to sign in. `identifier` is a handle, a DID, or a server's address. */
	signIn(identifier: string, options?: SignInOptions): Promise<void>
	/** Finishes a sign-in from what the account's server sent back. Resolves to the account and where to land. */
	completeSignIn(params: URLSearchParams): Promise<{ did: Did; returnTo: string | null }>
	/** Signs one account out and tells its server; the others are untouched. */
	signOut(did: Did): Promise<void>
	/** Whose handle this is, signed in here or not; null when nobody has it. */
	resolveHandle(handle: string): Promise<Did | null>
	/** The add-ons the account's sign-in was granted. Never fails: unknown means none. */
	addOns(did: Did): Promise<ScopeAddOn[]>
}

/** The account's sign-in has run out or been revoked. */
export class SessionExpiredError extends Error {
	constructor(readonly did: Did) {
		super('This account needs to sign in again')
		this.name = 'SessionExpiredError'
	}
}

export const accountName = (account: Pick<Account, 'displayName' | 'handle'>): string =>
	account.displayName?.trim() || account.handle
