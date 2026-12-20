import { afterEach, describe, expect, test } from 'bun:test'
import type { NodeOAuthClient, OAuthSession } from '@atproto/oauth-client-node'
import type { Cookie } from 'elysia'
import type { DashboardSessionStatus } from './dashboard-reads'
import {
	authenticateAccount,
	authenticateRequest,
	clearSessionCache,
	invalidateSessionCache,
	requireAccount,
	requireAuth,
	SESSION_COOKIE_NAME,
} from './wisp-auth'

const DID = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'

const cookies = (did?: string): Record<string, Cookie<unknown>> =>
	(did ? { [SESSION_COOKIE_NAME]: { value: did } } : {}) as unknown as Record<string, Cookie<unknown>>

interface StubClient {
	client: NodeOAuthClient
	restores: string[]
	settle: (sub: string) => void
}

/**
 * A client whose `restore` only resolves when the test releases it, so a burst
 * of callers can be observed while the first restore is still in flight.
 */
const stubClient = (options: { fail?: boolean; session?: OAuthSession | null } = {}): StubClient => {
	const restores: string[] = []
	const waiting = new Map<string, () => void>()

	const client = {
		restore: (sub: string) => {
			restores.push(sub)
			return new Promise((resolve, reject) => {
				waiting.set(sub, () => {
					if (options.fail) reject(new Error('restore failed'))
					else resolve(options.session === undefined ? ({ did: sub, sub } as unknown as OAuthSession) : options.session)
				})
			})
		},
	} as unknown as NodeOAuthClient

	return {
		client,
		restores,
		settle: (sub) => {
			waiting.get(sub)?.()
			waiting.delete(sub)
		},
	}
}

afterEach(() => {
	clearSessionCache()
})

describe('authenticateRequest', () => {
	test('returns null without a session cookie and never restores', async () => {
		const stub = stubClient()
		expect(await authenticateRequest(stub.client, cookies())).toBeNull()
		expect(stub.restores).toEqual([])
	})

	test('rejects a request carrying the session cookie twice', async () => {
		const stub = stubClient()
		const header = `${SESSION_COOKIE_NAME}=${DID}; ${SESSION_COOKIE_NAME}=other`

		expect(await authenticateRequest(stub.client, cookies(DID), header)).toBeNull()
		expect(stub.restores).toEqual([])
	})

	test('collapses a burst of concurrent requests into one restore', async () => {
		const stub = stubClient()
		const pending = Array.from({ length: 8 }, () => authenticateRequest(stub.client, cookies(DID)))

		// All eight are now waiting on the same in-flight restore.
		expect(stub.restores).toEqual([DID])

		stub.settle(DID)
		const results = await Promise.all(pending)

		expect(stub.restores).toEqual([DID])
		for (const result of results) expect(result?.did).toBe(DID)
	})

	test('answers later requests from the cache', async () => {
		const stub = stubClient()
		const first = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		await first

		expect(await authenticateRequest(stub.client, cookies(DID))).not.toBeNull()
		expect(stub.restores).toEqual([DID])
	})

	test('invalidating forces the next request to restore again', async () => {
		const stub = stubClient()
		const first = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		await first

		invalidateSessionCache(DID)
		const second = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		await second

		expect(stub.restores).toEqual([DID, DID])
	})

	test('does not cache a failed restore', async () => {
		const stub = stubClient({ fail: true })
		const first = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		expect(await first).toBeNull()

		const second = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		expect(await second).toBeNull()

		// A user signing in right now must not be held out by a cached failure.
		expect(stub.restores).toEqual([DID, DID])
	})

	test('does not cache a missing session', async () => {
		const stub = stubClient({ session: null })
		const first = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		expect(await first).toBeNull()

		const second = authenticateRequest(stub.client, cookies(DID))
		stub.settle(DID)
		expect(await second).toBeNull()

		expect(stub.restores).toEqual([DID, DID])
	})
})

describe('requireAuth', () => {
	test('throws when there is no session', async () => {
		const stub = stubClient()
		await expect(requireAuth(stub.client, cookies())).rejects.toThrow('Authentication required')
	})
})

describe('authenticateAccount', () => {
	const inAnHour = () => new Date(Date.now() + 3_600_000).toISOString()
	const live = (): DashboardSessionStatus => ({ expiresAt: Date.now() / 1000 + 86_400, tokenExpiresAt: inAnHour() })

	/** The replica's answer for the session row, counting how often it is asked. */
	const reads = (status: DashboardSessionStatus | null | Error) => {
		const asked: string[] = []
		return {
			asked,
			getSessionStatus: async (did: string) => {
				asked.push(did)
				if (status instanceof Error) throw status
				return status
			},
		}
	}

	test('a live session row authenticates without restoring the session', async () => {
		const stub = stubClient()
		const replica = reads(live())
		const account = await authenticateAccount(stub.client, replica, cookies(DID))
		expect(account?.did).toBe(DID)
		expect(account?.session.did).toBe(DID)
		expect(stub.restores).toEqual([])

		// A burst of later requests is answered from the cache.
		await Promise.all(Array.from({ length: 4 }, () => authenticateAccount(stub.client, replica, cookies(DID))))
		expect(replica.asked).toEqual([DID])
	})

	test('the session is restored, once and through the shared cache, when a route first uses the PDS', async () => {
		const calls: string[] = []
		const session = {
			did: DID,
			fetchHandler: async (pathname: string) => {
				calls.push(pathname)
				return new Response('{}')
			},
			getTokenInfo: async () => ({ aud: 'https://pds.example', scope: 'atproto' }),
		} as unknown as OAuthSession
		const stub = stubClient({ session })
		const account = await authenticateAccount(stub.client, reads(live()), cookies(DID))

		const first = account!.session.fetchHandler('/xrpc/one')
		stub.settle(DID)
		await first
		await account!.session.fetchHandler('/xrpc/two')
		expect((await account!.session.getTokenInfo(false)).aud).toBe('https://pds.example')
		expect(calls).toEqual(['/xrpc/one', '/xrpc/two'])
		expect(stub.restores).toEqual([DID])
		// requireAuth for the same DID reuses that restore.
		expect((await authenticateRequest(stub.client, cookies(DID)))?.session).toBe(session)
		expect(stub.restores).toEqual([DID])
	})

	test('a missing, expired or soon-to-refresh row falls back to the full restore', async () => {
		const expired = { expiresAt: Date.now() / 1000 - 1, tokenExpiresAt: inAnHour() }
		const refreshing = {
			expiresAt: Date.now() / 1000 + 86_400,
			tokenExpiresAt: new Date(Date.now() + 30_000).toISOString(),
		}
		const garbled = { expiresAt: Date.now() / 1000 + 86_400, tokenExpiresAt: 'soon' }
		for (const status of [null, expired, refreshing, garbled, new Error('replica and primary both failed')]) {
			clearSessionCache()
			const stub = stubClient()
			const pending = authenticateAccount(stub.client, reads(status), cookies(DID))
			await Bun.sleep(0)
			expect(stub.restores).toEqual([DID])
			stub.settle(DID)
			expect((await pending)?.did).toBe(DID)
		}
	})

	test('a row with no token expiry is live', async () => {
		const stub = stubClient()
		const account = await authenticateAccount(
			stub.client,
			reads({ expiresAt: Date.now() / 1000 + 60, tokenExpiresAt: null }),
			cookies(DID),
		)
		expect(account?.did).toBe(DID)
		expect(stub.restores).toEqual([])
	})

	test('no cookie, or the cookie twice, is unauthenticated without a read', async () => {
		const stub = stubClient()
		const replica = reads(live())
		expect(await authenticateAccount(stub.client, replica, cookies())).toBeNull()
		const header = `${SESSION_COOKIE_NAME}=${DID}; ${SESSION_COOKIE_NAME}=other`
		expect(await authenticateAccount(stub.client, replica, cookies(DID), header)).toBeNull()
		expect(replica.asked).toEqual([])
		await expect(requireAccount(stub.client, replica, cookies())).rejects.toThrow('Authentication required')
	})

	test('a session the restore cannot find is not authenticated, and not cached', async () => {
		const stub = stubClient({ session: null })
		const replica = reads(null)
		const first = authenticateAccount(stub.client, replica, cookies(DID))
		await Bun.sleep(0)
		stub.settle(DID)
		expect(await first).toBeNull()
		const second = authenticateAccount(stub.client, replica, cookies(DID))
		await Bun.sleep(0)
		stub.settle(DID)
		expect(await second).toBeNull()
		expect(replica.asked).toEqual([DID, DID])
	})

	test('invalidating drops the account answer too', async () => {
		const stub = stubClient()
		const replica = reads(live())
		await authenticateAccount(stub.client, replica, cookies(DID))
		invalidateSessionCache(DID)
		await authenticateAccount(stub.client, replica, cookies(DID))
		expect(replica.asked).toEqual([DID, DID])
	})
})
