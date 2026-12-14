import type { Did } from '@atcute/lexicons'

/**
 * Accounts that have signed in on this device, newest first: who they are as last seen, so they
 * are listed as themselves at once and offered again after signing out. The landing page's
 * account picker reads the same key (`did` and `handle` are all it needs).
 */
const KEY = 'wisp-accounts'
const LIMIT = 12

export interface RememberedAccount {
	did: Did
	handle: string
	displayName?: string
	avatar?: string
	pds?: string
	/** When it first signed in here; signed-in accounts are listed in this order. */
	addedAt?: number
}

const isRemembered = (value: unknown): value is RememberedAccount =>
	typeof value === 'object' &&
	value !== null &&
	typeof (value as RememberedAccount).did === 'string' &&
	typeof (value as RememberedAccount).handle === 'string'

export function readRemembered(storage: Pick<Storage, 'getItem'> = localStorage): RememberedAccount[] {
	try {
		const parsed: unknown = JSON.parse(storage.getItem(KEY) ?? '[]')
		return Array.isArray(parsed) ? parsed.filter(isRemembered) : []
	} catch {
		return []
	}
}

/** Puts the account first, keeping what was known about it where the update says nothing. */
export function remember(
	account: RememberedAccount,
	storage: Pick<Storage, 'getItem' | 'setItem'> = localStorage,
): RememberedAccount[] {
	const all = readRemembered(storage)
	const known = all.find((other) => other.did === account.did)
	const merged = { ...known, ...account, addedAt: known?.addedAt ?? account.addedAt ?? Date.now() }
	const next = [merged, ...all.filter((other) => other.did !== account.did)].slice(0, LIMIT)
	try {
		storage.setItem(KEY, JSON.stringify(next))
	} catch {
		// Storage that refuses writes only costs the shortcut.
	}
	return next
}

export function forget(did: Did, storage: Pick<Storage, 'getItem' | 'setItem'> = localStorage): void {
	try {
		storage.setItem(KEY, JSON.stringify(readRemembered(storage).filter((account) => account.did !== did)))
	} catch {}
}

export const REMEMBERED_KEY = KEY
