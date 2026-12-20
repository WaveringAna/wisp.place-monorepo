import type { Did } from '@atproto/api'
import type { NodeOAuthClient, OAuthSession } from '@atproto/oauth-client-node'
import { countCookieOccurrences } from '@wispplace/private-sites'
import type { Cookie } from 'elysia'
import type { DashboardReadRouter, DashboardReads, DashboardSessionStatus } from './dashboard-reads'
import { logger } from './logger'
import { dashboardReadYourWritesCookie } from './read-your-writes'

// __Host- prevents user-content subdomains from tossing a competing account cookie.
export const SESSION_COOKIE_NAME = process.env.NODE_ENV === 'production' ? '__Host-did' : 'did'

export interface AuthenticatedContext {
	did: Did
	session: OAuthSession
}

/** The part of a session the routes use: calls to the account's PDS and its token's audience and scope. */
export type AccountSession = Pick<OAuthSession, 'did' | 'fetchHandler' | 'getTokenInfo'>

/** An account known to be signed in, whose session is restored only when a route first talks to its PDS. */
export interface AuthenticatedAccount {
	did: Did
	session: AccountSession
}

/**
 * How long one restored session answers further requests from the same DID.
 *
 * `client.restore` takes a cluster-wide Postgres advisory lock and reads
 * `oauth_sessions`, both on the primary. From a region that is a few hundred
 * milliseconds from the primary that is roughly three serialized round trips
 * per request, and because every request for one user contends on the same lock
 * name they could not overlap: opening the editor fires seven API calls plus one
 * per site, and they queued behind each other.
 *
 * This caches only the answer to "does this DID have a live session", which is
 * all most routes need. It does not cache tokens: the session object still
 * resolves its token set through the lock on every call it makes to a PDS, so
 * refresh-token rotation stays serialized cluster-wide. The cost is that a
 * session revoked on another node keeps answering here until the entry lapses.
 */
const SESSION_CACHE_TTL_MS = 30_000
const SESSION_CACHE_MAX = 2_000

/**
 * A stored access token must outlast this for the account check to accept the
 * session without restoring it. The OAuth client refreshes a token once it is
 * within 10 s plus a random 0-30 s of expiry, so a token this far from expiry
 * is one `restore` would also have used as it is.
 */
const TOKEN_FRESHNESS_MS = 40_000

interface CacheEntry<T> {
	pending: Promise<T | null>
	expiresAt: number
}

/**
 * Per-DID answers, collapsing concurrent requests for the same DID.
 *
 * The in-flight promise is what gets cached, not just its result. A cold page
 * load arrives as a burst of parallel requests, and without this they would all
 * miss and then serialize on the advisory lock one after another. A DID with no
 * session must not stay cached as a negative answer: the user may be signing
 * in right now.
 */
const createInFlightCache = <T>() => {
	const entries = new Map<string, CacheEntry<T>>()

	const dropEntry = (did: string, entry: CacheEntry<T>): void => {
		// Only drop our own entry; a later request may already have replaced it.
		if (entries.get(did) === entry) entries.delete(did)
	}

	return {
		get(did: string, load: () => Promise<T | null>): Promise<T | null> {
			const now = Date.now()
			const cached = entries.get(did)
			if (cached && cached.expiresAt > now) {
				entries.delete(did)
				entries.set(did, cached)
				return cached.pending
			}

			const entry: CacheEntry<T> = {
				expiresAt: now + SESSION_CACHE_TTL_MS,
				pending: load().then(
					(value) => {
						if (!value) dropEntry(did, entry)
						return value
					},
					(err) => {
						dropEntry(did, entry)
						throw err
					},
				),
			}

			entries.delete(did)
			if (entries.size >= SESSION_CACHE_MAX) {
				// Insertion-ordered, and every hit re-inserts, so this is the oldest.
				const oldest = entries.keys().next()
				if (!oldest.done) entries.delete(oldest.value)
			}
			entries.set(did, entry)
			return entry.pending
		},
		delete: (did: string) => entries.delete(did),
		clear: () => entries.clear(),
	}
}

const sessionCache = createInFlightCache<AuthenticatedContext>()
const accountCache = createInFlightCache<AuthenticatedAccount>()

const restoreSession = (client: NodeOAuthClient, did: Did): Promise<AuthenticatedContext | null> =>
	sessionCache.get(did, async () => {
		const session = await client.restore(did, 'auto')
		return session ? { did, session } : null
	})

/** Forget a cached session. Call this whenever a session is revoked here. */
export const invalidateSessionCache = (did: string): void => {
	sessionCache.delete(did)
	accountCache.delete(did)
}

/** Forget every cached session. */
export const clearSessionCache = (): void => {
	sessionCache.clear()
	accountCache.clear()
}

/** The signed session cookie's DID, unless the request carries that cookie more than once. */
const sessionDid = (cookies: Record<string, Cookie<unknown>>, rawCookieHeader?: string | null): Did | null => {
	if (rawCookieHeader !== undefined && countCookieOccurrences(rawCookieHeader, SESSION_COOKIE_NAME) > 1) {
		return null
	}
	return (cookies[SESSION_COOKIE_NAME]?.value as Did | undefined) || null
}

export const authenticateRequest = async (
	client: NodeOAuthClient,
	cookies: Record<string, Cookie<unknown>>,
	rawCookieHeader?: string | null,
): Promise<AuthenticatedContext | null> => {
	try {
		const did = sessionDid(cookies, rawCookieHeader)
		if (!did) return null

		return await restoreSession(client, did)
	} catch (err) {
		logger.error('[Auth] Authentication error', err)
		return null
	}
}

export const requireAuth = async (
	client: NodeOAuthClient,
	cookies: Record<string, Cookie<unknown>>,
	rawCookieHeader?: string | null,
): Promise<AuthenticatedContext> => {
	const auth = await authenticateRequest(client, cookies, rawCookieHeader)
	if (!auth) {
		throw new Error('Authentication required')
	}
	return auth
}

const isLiveSession = (status: DashboardSessionStatus, now: number): boolean => {
	if (status.expiresAt * 1000 <= now) return false
	if (status.tokenExpiresAt === null) return true
	const tokenExpiresAt = Date.parse(status.tokenExpiresAt)
	return Number.isFinite(tokenExpiresAt) && tokenExpiresAt - now > TOKEN_FRESHNESS_MS
}

/** A session restored on first use, through the same cache as {@link requireAuth}. */
const lazySession = (client: NodeOAuthClient, did: Did): AccountSession => {
	const restored = async (): Promise<OAuthSession> => {
		const auth = await restoreSession(client, did)
		if (!auth) throw new Error('Authentication required')
		return auth.session
	}
	return {
		did: did as OAuthSession['did'],
		fetchHandler: async (pathname, init) => (await restored()).fetchHandler(pathname, init),
		getTokenInfo: async (refresh) => (await restored()).getTokenInfo(refresh),
	}
}

/**
 * Authenticates from the session row alone, for routes that mostly read the
 * database. `reads` answers from the local replica when it can, so a signed-in
 * account costs no primary round trip; the session is restored only if the
 * route then talks to the PDS. A missing, expiring or unreadable row falls back
 * to {@link authenticateRequest}'s full restore on the primary, which also
 * covers a sign-in the replica has not replayed yet.
 */
export const authenticateAccount = async (
	client: NodeOAuthClient,
	reads: Pick<DashboardReads, 'getSessionStatus'>,
	cookies: Record<string, Cookie<unknown>>,
	rawCookieHeader?: string | null,
): Promise<AuthenticatedAccount | null> => {
	try {
		const did = sessionDid(cookies, rawCookieHeader)
		if (!did) return null

		return await accountCache.get(did, async () => {
			const status = await reads.getSessionStatus(did).catch(() => null)
			if (status && isLiveSession(status, Date.now())) return { did, session: lazySession(client, did) }
			return await restoreSession(client, did)
		})
	} catch (err) {
		logger.error('[Auth] Authentication error', err)
		return null
	}
}

export const requireAccount = async (
	client: NodeOAuthClient,
	reads: Pick<DashboardReads, 'getSessionStatus'>,
	cookies: Record<string, Cookie<unknown>>,
	rawCookieHeader?: string | null,
): Promise<AuthenticatedAccount> => {
	const account = await authenticateAccount(client, reads, cookies, rawCookieHeader)
	if (!account) {
		throw new Error('Authentication required')
	}
	return account
}

/**
 * The derive for dashboard routes that mostly read: the request's reads, routed
 * by its read-your-writes cookie, and the account they authenticated.
 */
export const deriveAccountReads = (client: NodeOAuthClient, router: DashboardReadRouter, cookieSecret: string) => {
	const readYourWrites = dashboardReadYourWritesCookie(cookieSecret)
	return async ({ cookie, request }: { cookie: Record<string, Cookie<unknown>>; request: Request }) => {
		const cookieHeader = request.headers.get('cookie')
		const reads = router.forRequest(readYourWrites.minLsn(cookieHeader))
		return { auth: await requireAccount(client, reads, cookie, cookieHeader), reads }
	}
}
