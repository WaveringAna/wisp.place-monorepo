import type {} from '@atcute/atproto'
import { Client, type FetchHandler, ok, simpleFetchHandler } from '@atcute/client'
import {
	AtprotoWebDidDocumentResolver,
	CompositeDidDocumentResolver,
	DidNotFoundError,
	LocalActorResolver,
	PlcDidDocumentResolver,
	XrpcHandleResolver,
} from '@atcute/identity-resolver'
import type { ActorIdentifier, Did, Handle } from '@atcute/lexicons'
import {
	type ClientAssertionFetcher,
	configureOAuth,
	createAuthorizationUrl,
	deleteStoredSession,
	finalizeAuthorization,
	getSession,
	listStoredSessions,
	OAuthResponseError,
	OAuthUserAgent,
	TokenRefreshError,
} from '@atcute/oauth-browser-client'
import { missingCapabilities, wispDashboardRequiredCapabilities } from '@wispplace/constants/oauth-scopes'
import type { DashboardConfig } from '../config'
import { createStore } from '../store'
import { grantedAddOns, isScopeAddOn, type ScopeAddOn, withAddOns } from './add-ons'
import { forget, REMEMBERED_KEY, type RememberedAccount, readRemembered, remember } from './remembered'
import { type Account, SessionExpiredError, type Sessions } from './types'

/** Prefix of everything the OAuth library keeps in localStorage; the landing page looks for it too. */
export const OAUTH_STORAGE = 'wisp-oauth'

/** What a sign-in carries through the trip to the account's server and back. */
interface SignInState {
	returnTo: string | null
	/** Asked with the permissions spelled out, so a short grant is final rather than a reason to ask again. */
	spelledOut: boolean
	/** The add-ons asked for on top, so asking again asks for the same. */
	addOns: ScopeAddOn[]
}

const isSignInState = (value: unknown): value is SignInState =>
	typeof value === 'object' && value !== null && 'spelledOut' in value

/** Only a path on this site, so a stored value cannot send the browser elsewhere. */
const localPath = (value: string | null | undefined): string | null =>
	typeof value === 'string' && /^\/(?![/\\])/.test(value) ? value : null

const looksLikeServer = (identifier: string) => /^https?:\/\//i.test(identifier)

/** The server does not know the permission sets wisp publishes; the same permissions can be asked for by name. */
const rejectsPermissionSets = (error: unknown) => error instanceof OAuthResponseError && error.error === 'invalid_scope'

/** wisp will not vouch for this session again: it began in another browser, or the key it was signed with is retired. */
class SignInEndedError extends Error {
	override name = 'SignInEndedError'
}

/** The answers of main-app's assertion endpoint that end a session for good (lib/dashboard-assertion.ts). */
const ENDS_SIGN_IN = new Set(['device_mismatch', 'key_retired'])

/**
 * Asks wisp to vouch for this client to the account's server, which is what lets a sign-in last
 * months. The proof shows the request comes from whoever holds the session's key; wisp never sees a token.
 */
function assertionFetcher(endpoint: string): ClientAssertionFetcher {
	return async ({ aud, createDpopProof }) => {
		const response = await fetch(endpoint, {
			method: 'POST',
			headers: { dpop: await createDpopProof(endpoint), 'content-type': 'application/json' },
			body: JSON.stringify({ aud }),
			credentials: 'same-origin',
		})
		const answer = (await response.json().catch(() => null)) as { assertion?: unknown; error?: unknown } | null
		if (response.ok && typeof answer?.assertion === 'string') {
			return {
				client_assertion_type: 'urn:ietf:params:oauth:client-assertion-type:jwt-bearer',
				client_assertion: answer.assertion,
			}
		}
		if (typeof answer?.error === 'string' && ENDS_SIGN_IN.has(answer.error)) throw new SignInEndedError(answer.error)
		throw new Error(
			response.status === 429
				? 'too many sign-ins from here, try again in a while'
				: `wisp.place could not renew the sign-in (${response.status})`,
		)
	}
}

/** An account's public profile, read from its own server without signing in. */
async function lookUp(did: Did, pds: string): Promise<Partial<RememberedAccount>> {
	const anyone = new Client({ handler: simpleFetchHandler({ service: pds }) })
	const [repo, profile] = await Promise.all([
		ok(anyone.get('com.atproto.repo.describeRepo', { params: { repo: did } })).catch(() => null),
		ok(
			anyone.get('com.atproto.repo.getRecord', {
				params: { repo: did, collection: 'app.bsky.actor.profile', rkey: 'self' },
			}),
		).catch(() => null),
	])
	const handle = repo ? { handle: repo.handle } : {}
	// A profile that could not be read says nothing: what was known about the account stays.
	if (!profile) return handle
	const value = profile.value as { displayName?: unknown; avatar?: { ref?: { $link?: unknown } } }
	const avatarCid = value.avatar?.ref?.$link
	return {
		...handle,
		displayName: typeof value.displayName === 'string' ? value.displayName : undefined,
		avatar:
			typeof avatarCid === 'string'
				? `${pds}/xrpc/com.atproto.sync.getBlob?did=${encodeURIComponent(did)}&cid=${encodeURIComponent(avatarCid)}`
				: undefined,
	}
}

/**
 * Sign-ins kept in this browser, one per account, all usable at once. Requests go from the browser
 * straight to each account's own server; wisp's servers never hold a token.
 */
export function createOAuthSessions(config: DashboardConfig): Sessions {
	const handleResolver = new XrpcHandleResolver({ serviceUrl: config.identity.handleResolverUrl })
	configureOAuth({
		metadata: { client_id: config.oauth.clientId, redirect_uri: config.oauth.redirectUri },
		identityResolver: new LocalActorResolver({
			handleResolver,
			didDocumentResolver: new CompositeDidDocumentResolver({
				methods: {
					plc: new PlcDidDocumentResolver(
						config.identity.plcDirectoryUrl ? { apiUrl: config.identity.plcDirectoryUrl } : undefined,
					),
					web: new AtprotoWebDidDocumentResolver(),
				},
			}),
		}),
		...(config.oauth.assertionEndpoint
			? { fetchClientAssertion: assertionFetcher(config.oauth.assertionEndpoint) }
			: {}),
		storageName: OAUTH_STORAGE,
	})

	const expired = new Set<Did>()

	const read = (): Account[] => {
		const known = new Map(readRemembered().map((account) => [account.did, account]))
		return listStoredSessions()
			.map((did) => ({ did, ...known.get(did) }))
			.sort((a, b) => (a.addedAt ?? Number.MAX_SAFE_INTEGER) - (b.addedAt ?? Number.MAX_SAFE_INTEGER))
			.map(
				(entry): Account => ({
					did: entry.did,
					handle: entry.handle ?? entry.did,
					displayName: entry.displayName,
					avatar: entry.avatar,
					pds: entry.pds ?? '',
					status: expired.has(entry.did) ? 'expired' : 'ready',
				}),
			)
	}

	const accounts = createStore<readonly Account[]>(read())
	const refresh = () => accounts.set(read())

	const agents = new Map<Did, Promise<OAuthUserAgent>>()

	// Another tab signed an account in or out, renewed its sign-in, or learned a new name for one. What
	// this tab held for that account (its agent, a verdict that it had expired) is older than what was stored.
	const SESSION_KEY = `${OAUTH_STORAGE}:sessions:`
	window.addEventListener('storage', (event) => {
		if (event.key === null) {
			agents.clear()
			expired.clear()
		} else if (event.key.startsWith(SESSION_KEY)) {
			const did = event.key.slice(SESSION_KEY.length) as Did
			agents.delete(did)
			expired.delete(did)
		} else if (event.key !== REMEMBERED_KEY) {
			return
		}
		refresh()
	})

	const agentFor = (did: Did): Promise<OAuthUserAgent> => {
		const existing = agents.get(did)
		if (existing) return existing
		const made = getSession(did, { allowStale: true }).then((session) => new OAuthUserAgent(session))
		agents.set(did, made)
		made.catch(() => agents.delete(did))
		return made
	}

	const expire = (did: Did): never => {
		expired.add(did)
		agents.delete(did)
		refresh()
		throw new SessionExpiredError(did)
	}

	const handlerFor =
		(did: Did): FetchHandler =>
		async (pathname, init) => {
			if (expired.has(did)) throw new SessionExpiredError(did)
			const agent = await agentFor(did).catch(() => expire(did))
			const response = await agent.handle(pathname, init)
			if (response.status !== 401) return response
			// The library has already tried one refresh. A 401 that survives it is either the sign-in
			// being gone, or this one request being refused; asking for the session tells them apart.
			// A refresh that could not be attempted (wisp or the network not answering) is a failed
			// request, not a lost sign-in: it is thrown as what it is.
			await agent.getSession().catch((error: unknown) => {
				if (error instanceof TokenRefreshError || error instanceof SignInEndedError) expire(did)
				throw error
			})
			return response
		}

	/** Fills in who the account is, now and whenever its profile changes. */
	const describe = async (did: Did) => {
		const session = await getSession(did, { allowStale: true }).catch(() => null)
		if (!session) return
		const pds = session.info.aud.replace(/\/$/, '')
		const profile = await lookUp(did, pds)
		const known = readRemembered().find((account) => account.did === did)
		remember({ did, handle: known?.handle ?? did, ...profile, pds })
		refresh()
	}
	for (const account of accounts.get()) void describe(account.did)

	const addOns = async (did: Did): Promise<ScopeAddOn[]> => {
		try {
			return grantedAddOns((await getSession(did, { allowStale: true })).token.scope)
		} catch {
			return []
		}
	}

	/** What a sign-in asks for, decided once so asking a second way asks for the same. */
	interface Ask {
		returnTo: string | null
		create: boolean
		addOns: ScopeAddOn[]
		sso?: 'github'
	}

	const authorize = async (identifier: string, ask: Ask, spelledOut: boolean): Promise<URL> => {
		const state: SignInState = { returnTo: ask.returnTo, spelledOut, addOns: ask.addOns }
		return await createAuthorizationUrl({
			target: looksLikeServer(identifier)
				? { type: 'pds', serviceUrl: identifier }
				: { type: 'account', identifier: identifier as ActorIdentifier },
			scope: withAddOns(spelledOut ? config.oauth.legacyScope : config.oauth.scope, ask.addOns),
			state,
			...(ask.create ? { prompt: 'create' } : {}),
		})
	}

	const signIn = async (identifier: string, ask: Ask, spelledOut = config.oauth.scope === config.oauth.legacyScope) => {
		const url = await authorize(identifier, ask, spelledOut).catch((error: unknown) => {
			if (spelledOut || !rejectsPermissionSets(error)) throw error
			return authorize(identifier, ask, true)
		})
		if (ask.sso) url.searchParams.set('sso', ask.sso)
		window.location.assign(url)
		// The page is leaving; whoever awaits this should keep showing that it is on its way.
		await new Promise<never>(() => {})
	}

	return {
		accounts,
		ready: createStore(true),
		handlerFor,
		addOns,
		signIn: async (identifier, options = {}) => {
			const account = identifier.trim().replace(/^@/, '')
			// Only an add-on sign-in asks for add-ons, and then for the ones already held as well.
			const known = accounts.get().find((entry) => entry.did === account || entry.handle === account.toLowerCase())
			const held = options.addOn && known ? await addOns(known.did) : []
			await signIn(account, {
				returnTo: localPath(options.returnTo),
				create: options.create === true,
				addOns: options.addOn ? [...new Set([...held, options.addOn])] : [],
				sso: options.sso,
			})
		},
		resolveHandle: async (handle) => {
			try {
				return await handleResolver.resolve(handle as Handle)
			} catch (error) {
				if (error instanceof DidNotFoundError) return null
				throw error
			}
		},
		completeSignIn: async (params) => {
			const { session, state } = await finalizeAuthorization(params)
			const did = session.info.sub
			const carried: SignInState = isSignInState(state) ? state : { returnTo: null, spelledOut: true, addOns: [] }
			// A server that accepts the permission sets and then grants none of what they stand for:
			// ask once more, by name.
			const missing = missingCapabilities(session.token.scope, wispDashboardRequiredCapabilities())
			if (missing.length > 0 && !carried.spelledOut) {
				const addOns = Array.isArray(carried.addOns) ? carried.addOns.filter(isScopeAddOn) : []
				await signIn(did, { returnTo: localPath(carried.returnTo), create: false, addOns }, true)
			}
			expired.delete(did)
			agents.delete(did)
			remember({
				did,
				handle: readRemembered().find((account) => account.did === did)?.handle ?? did,
				pds: session.info.aud.replace(/\/$/, ''),
			})
			refresh()
			// Before the pane opens, so it greets the account by name; a PDS too slow to say who it is does not hold the sign-in up for long.
			await Promise.race([describe(did), new Promise((resolve) => setTimeout(resolve, 2500))])
			return { did, returnTo: carried.returnTo }
		},
		signOut: async (did) => {
			try {
				// Tells the account's server, so the sign-in cannot be used again.
				await (await agentFor(did)).signOut()
			} catch {
				// Already unusable; make sure this browser forgets it all the same.
				deleteStoredSession(did)
			}
			agents.delete(did)
			expired.delete(did)
			refresh()
		},
	}
}

export { forget as forgetAccount }
