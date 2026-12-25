import { P256PrivateKeyExportable } from '@atcute/crypto'
import { createServiceJwt } from '@atcute/xrpc-server/auth'
import { NO_ADDRESSES } from '@wispplace/constants'
import type { logsDuring } from '../lib/collected-logs'
import { createSiteAddresses } from '../lib/site-addresses'
import { createXrpcRoutes, type XrpcRouteDeps } from './xrpc'
import { createXrpcServiceJwtVerifier } from './xrpc-auth'

/**
 * Shared harness for the XRPC route tests. Requests go through the real Elysia
 * route, router and service-JWT verifier; only the database, the private-site
 * store and the callers' DID document hosts are faked, at the injected boundary.
 */

export const SERVICE_DID = 'did:web:wisp.place'
/** The usual caller, and a second account for not-yours cases. */
export const CALLER = 'did:web:caller.example'
export const OTHER = 'did:web:other.example'

const key = await P256PrivateKeyExportable.createKeypair()
const publicKeyMultibase = await key.exportPublicKey('multikey')

/** Every did:web:<host> caller signs with the same test key. */
export const verifier = createXrpcServiceJwtVerifier(
	{ did: SERVICE_DID, serviceIds: ['#wisp_xrpc'] },
	{
		resolver: async () => [{ address: '93.184.216.34', family: 4 }],
		transport: async ({ url }) => {
			const did = `did:web:${url.hostname}`
			return Response.json({
				id: did,
				verificationMethod: [{ id: `${did}#atproto`, controller: did, type: 'Multikey', publicKeyMultibase }],
			})
		},
	},
)

export const jwt = (
	lxm: `${string}.${string}.${string}`,
	options: { audience?: `did:web:${string}`; issuer?: `did:web:${string}`; issuedAt?: number; expiresIn?: number } = {},
) =>
	createServiceJwt({
		keypair: key,
		issuer: options.issuer ?? CALLER,
		audience: options.audience ?? `${SERVICE_DID}#wisp_xrpc`,
		lxm,
		issuedAt: options.issuedAt,
		expiresIn: options.expiresIn,
	})

export const unexpected = (name: string) =>
	(() => {
		throw new Error(`unexpected call: ${name}`)
	}) as never

export class PrivateSiteError extends Error {
	constructor(
		message: string,
		readonly code: 'invalidRequest' | 'notFound' | 'tooLarge',
	) {
		super(message)
	}
}

const addresses = createSiteAddresses({
	sql: unexpected('sql'),
	publishInvalidation: async () => {},
	hosts: { baseHost: 'wisp.place', sharedSitesHost: 'sites.wisp.place' },
	scheme: 'https',
})

/** Dependencies that fail loudly unless a test supplies the ones its request needs. */
export const deps = (overrides: Partial<XrpcRouteDeps> = {}): XrpcRouteDeps => ({
	claimCustomDomain: unexpected('claimCustomDomain'),
	claimDomain: unexpected('claimDomain'),
	createWebhookSecret: unexpected('createWebhookSecret'),
	deleteCustomDomain: unexpected('deleteCustomDomain'),
	deleteWebhookSecret: unexpected('deleteWebhookSecret'),
	deleteWispDomain: unexpected('deleteWispDomain'),
	getCustomDomainInfo: unexpected('getCustomDomainInfo'),
	getDomainsBySite: unexpected('getDomainsBySite'),
	getDomainsForDid: unexpected('getDomainsForDid'),
	getSitesByDid: unexpected('getSitesByDid'),
	getSitesWithDomainsForDid: unexpected('getSitesWithDomainsForDid'),
	getWebhookEventHistory: unexpected('getWebhookEventHistory'),
	isDomainRegistered: unexpected('isDomainRegistered'),
	isSupporter: unexpected('isSupporter'),
	listWebhookSecrets: unexpected('listWebhookSecrets'),
	rotateWebhookSecret: unexpected('rotateWebhookSecret'),
	updateCustomDomainRkey: unexpected('updateCustomDomainRkey'),
	updateCustomDomainVerification: unexpected('updateCustomDomainVerification'),
	updateWispDomainSite: unexpected('updateWispDomainSite'),
	waitForSiteCache: unexpected('waitForSiteCache'),
	eventualRead: {
		getDomainStatus: unexpected('getDomainStatus'),
		getDomainsForDid: unexpected('getDomainsForDid'),
		getDomainsForSite: unexpected('getDomainsForSite'),
		getSitesWithDomainsForDid: unexpected('getSitesWithDomainsForDid'),
	},
	siteAddresses: { ...addresses, read: async () => NO_ADDRESSES },
	publishAddressesInvalidation: async () => {},
	verifier,
	privateSites: {
		createSiteShare: unexpected('createSiteShare'),
		deleteOwnedPrivateSite: unexpected('deleteOwnedPrivateSite'),
		ingestPrivateSite: unexpected('ingestPrivateSite'),
		listOwnedPrivateSites: unexpected('listOwnedPrivateSites'),
		listSiteShares: unexpected('listSiteShares'),
		openOwnedPrivateSite: unexpected('openOwnedPrivateSite'),
		PrivateSiteError: PrivateSiteError as never,
		requireOwnedSite: unexpected('requireOwnedSite'),
		revokeSiteShare: unexpected('revokeSiteShare'),
		listShares: unexpected('listShares'),
	},
	transfers: {
		offer: unexpected('transfers.offer'),
		accept: unexpected('transfers.accept'),
		cancel: unexpected('transfers.cancel'),
		list: unexpected('transfers.list'),
	},
	syncSitesFromPublicRepo: unexpected('syncSitesFromPublicRepo'),
	connectSiteFenceReader: async () => null,
	deployProgress: { read: unexpected('deployProgress.read') },
	...overrides,
})

export const call = (routeDeps: XrpcRouteDeps, path: string, init: RequestInit = {}) =>
	createXrpcRoutes(routeDeps).handle(new Request(`http://localhost${path}`, init))

export const bearer = (token: string) => ({ authorization: `Bearer ${token}` })

/** A signed call to `nsid`, as CALLER unless `issuer` says otherwise. */
export const signedCall = async (
	routeDeps: XrpcRouteDeps,
	nsid: `${string}.${string}.${string}`,
	options: { query?: string; input?: unknown; issuer?: `did:web:${string}` } = {},
) => {
	const headers: Record<string, string> = bearer(await jwt(nsid, { issuer: options.issuer }))
	const init: RequestInit = { headers }
	if (options.input !== undefined) {
		headers['content-type'] = 'application/json'
		init.method = 'POST'
		init.body = JSON.stringify(options.input)
	}
	return call(routeDeps, `/xrpc/${nsid}${options.query ? `?${options.query}` : ''}`, init)
}

/** A procedure with no input body. */
export const signedPost = async (routeDeps: XrpcRouteDeps, nsid: `${string}.${string}.${string}`) =>
	call(routeDeps, `/xrpc/${nsid}`, { method: 'POST', headers: bearer(await jwt(nsid)) })

/** What a request logged, as [level, message] in the order it was logged. */
export const requestLogs = (entries: Awaited<ReturnType<typeof logsDuring>>) =>
	entries
		.filter((entry) => entry.message.startsWith('[XRPC]') && entry.message !== '[XRPC] Registered methods')
		// The collector answers newest first.
		.reverse()
		.map((entry) => [entry.level, entry.message])
