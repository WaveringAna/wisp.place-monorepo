import { createHash } from 'node:crypto'
import { json, XRPCError, XRPCRouter } from '@atcute/xrpc-server'
import {
	isValidWebhookSecretId,
	isValidWebhookSecretToken,
	WEBHOOK_SECRET_ENCRYPTION_ERROR,
} from '@wispplace/atproto-utils'
import { BASE_HOST } from '@wispplace/constants'
import {
	PlaceWispV2AccountGetStatus,
	PlaceWispV2DomainAddSite,
	PlaceWispV2DomainClaim,
	PlaceWispV2DomainClaimSubdomain,
	PlaceWispV2DomainDelete,
	PlaceWispV2DomainGetList,
	PlaceWispV2DomainGetStatus,
	PlaceWispV2DomainRemoveSite,
	PlaceWispV2DomainSetDefault,
	PlaceWispV2DomainVerify,
	PlaceWispV2SecretCreate,
	PlaceWispV2SecretDelete,
	PlaceWispV2SecretList,
	PlaceWispV2SecretRotate,
	PlaceWispV2SiteAwaitRecord,
	PlaceWispV2SiteDelete,
	PlaceWispV2SiteGetDomains,
	PlaceWispV2SiteGetList,
	PlaceWispV2SiteSetAddress,
	PlaceWispV2SiteSync,
	PlaceWispV2WebhookListDeliveries,
} from '@wispplace/lexicons/atcute'
import { createLogger } from '@wispplace/observability'
import { Elysia } from 'elysia'
import { accountLimits } from '../lib/account-limits'
import { publishDomainCacheInvalidation } from '../lib/cache-invalidation'
import type * as database from '../lib/db'
import { type DeployProgress, DeployProgressError } from '../lib/deploy-progress'
import { verifyCustomDomain } from '../lib/dns-verify'
import { extractWispHandle, isValidHandle, normalizeDomain, toDomain, validateCustomDomain } from '../lib/domain-utils'
import type { BackfillResult } from '../lib/pds-backfill'
import { PublicRepoUnavailableError } from '../lib/public-site-records'
import { type SiteAddress, SiteAddressError, type SiteAddresses } from '../lib/site-addresses'
import { flagSitesNeedingAttention, type SiteFenceReader } from '../lib/site-attention'
import type { AcceptedTransfer, Transfers } from '../lib/transfers'
import { createTtlMemoryStore } from '../lib/ttl-memory-store'
import { type Lxm, resolveXrpcCaller, type XrpcCaller, type XrpcServiceJwtVerifier } from './xrpc-auth'
import { lexiconDid, lexiconNsid, lexiconUri } from './xrpc-formats'
import { type PrivateSiteMethodDeps, registerPrivateSiteMethods } from './xrpc-private-site'
import { registerTransferMethods } from './xrpc-transfers'

const logger = createLogger('main-app')
const isLocalDev = Bun.env.LOCAL_DEV === 'true'

// Legacy spellings, rewritten to the canonical NSID before the router sees the
// request; the router itself only knows canonical NSIDs.
const NSID_ALIASES: Record<string, string> = {
	'place.wisp.v2.domain.add-site': 'place.wisp.v2.domain.addSite',
	'place.wisp.v2.domain.addsite': 'place.wisp.v2.domain.addSite',
	'place.wisp.v2.domain.claim-subdomain': 'place.wisp.v2.domain.claimSubdomain',
	'place.wisp.v2.domain.claimsubdomain': 'place.wisp.v2.domain.claimSubdomain',
	'place.wisp.v2.domain.claimsub-domain': 'place.wisp.v2.domain.claimSubdomain',
	'place.wisp.v2.domain.get-list': 'place.wisp.v2.domain.getList',
	'place.wisp.v2.domain.getlist': 'place.wisp.v2.domain.getList',
	'place.wisp.v2.domain.getstatus': 'place.wisp.v2.domain.getStatus',
	'place.wisp.v2.domain.get-status': 'place.wisp.v2.domain.getStatus',
	'place.wisp.v2.site.delete-site': 'place.wisp.v2.site.delete',
	'place.wisp.v2.site.deletesite': 'place.wisp.v2.site.delete',
	'place.wisp.v2.site.get-domains': 'place.wisp.v2.site.getDomains',
	'place.wisp.v2.site.getdomains': 'place.wisp.v2.site.getDomains',
	'place.wisp.v2.site.get-list': 'place.wisp.v2.site.getList',
	'place.wisp.v2.site.getlist': 'place.wisp.v2.site.getList',
	'place.wisp.v2.site.set-address': 'place.wisp.v2.site.setAddress',
	'place.wisp.v2.site.setaddress': 'place.wisp.v2.site.setAddress',
	'place.wisp.v2.domain.set-default': 'place.wisp.v2.domain.setDefault',
	'place.wisp.v2.domain.setdefault': 'place.wisp.v2.domain.setDefault',
}

const toIsoFromEpoch = (epoch: unknown): string | undefined => {
	let numeric: number | undefined

	if (typeof epoch === 'number') {
		numeric = epoch
	} else if (typeof epoch === 'string') {
		numeric = Number(epoch)
	}

	if (!Number.isFinite(numeric)) {
		return undefined
	}

	const ms = numeric! < 1_000_000_000_000 ? numeric! * 1000 : numeric!
	const date = new Date(ms)

	if (Number.isNaN(date.getTime())) {
		return undefined
	}

	return date.toISOString()
}

const mapSiteDomains = (
	mappedDomains: Array<{
		type: 'wisp' | 'custom'
		domain: string
		verified?: boolean
	}>,
): Omit<PlaceWispV2SiteGetDomains.SiteDomain, '$type'>[] => {
	return mappedDomains
		.map((entry) => {
			const verified = entry.type === 'wisp' || Boolean(entry.verified)
			return {
				domain: entry.domain,
				kind: entry.type,
				status: verified ? ('verified' as const) : ('pendingVerification' as const),
				verified,
			}
		})
		.sort((a, b) => a.domain.localeCompare(b.domain))
}

type DidString = XrpcCaller['did']

const siteAddressSummary = (siteRkey: string, address: SiteAddress | null) =>
	address ? { siteRkey, domain: address.domain, url: lexiconUri(address.url), pinned: address.pinned } : undefined

/** A claim the caller cannot use, as the address methods report it. */
const rethrowAddressError = (err: unknown): never => {
	if (err instanceof SiteAddressError) {
		if (err.kind === 'not_found') notFound('not one of your wisp subdomains')
		invalidDomain('not a wisp subdomain')
	}
	throw err
}

const buildCustomDnsInstructions = (domain: string, did: DidString, challengeId: string) => {
	return {
		challengeId,
		txtName: `_wisp.${domain}`,
		txtValue: did,
		cnameTarget: `${challengeId}.dns.${BASE_HOST}`,
	}
}

const authRequired = (): never => {
	throw new XRPCError({ status: 401, error: 'AuthenticationRequired', message: 'authentication required' })
}

const invalidDomain = (message: string): never => {
	throw new XRPCError({
		status: 400,
		error: 'InvalidDomain',
		message,
	})
}

const alreadyClaimed = (message: string): never => {
	throw new XRPCError({
		status: 409,
		error: 'AlreadyClaimed',
		message,
	})
}

const domainLimitReached = (): never => {
	throw new XRPCError({
		status: 400,
		error: 'DomainLimitReached',
		message: 'free tier users can claim up to 3 wisp subdomains',
	})
}

const siteNotReady = (): never => {
	throw new XRPCError({
		status: 503,
		error: 'SiteNotReady',
		message: 'the site is still being processed; try again in a moment',
	})
}

const notFound = (message = 'domain not found'): never => {
	throw new XRPCError({
		status: 404,
		error: 'NotFound',
		message,
	})
}

const invalidRequest = (message: string): never => {
	throw new XRPCError({
		status: 400,
		error: 'InvalidRequest',
		message,
	})
}

const alreadyExists = (message: string): never => {
	throw new XRPCError({
		status: 409,
		error: 'AlreadyExists',
		message,
	})
}

const webhookSecretEncryptionUnavailable = (): never => {
	throw new XRPCError({
		status: 503,
		error: 'WebhookSecretEncryptionUnavailable',
		message: WEBHOOK_SECRET_ENCRYPTION_ERROR,
	})
}

const isWebhookSecretEncryptionUnavailable = (error: unknown): boolean =>
	error instanceof Error && error.message === WEBHOOK_SECRET_ENCRYPTION_ERROR

const serializeBodyForForwarding = (body: unknown): string | undefined => {
	if (body === undefined || body === null) {
		return undefined
	}

	if (typeof body === 'string') {
		return body
	}

	return JSON.stringify(body)
}

const prepareXrpcRequest = async (request: Request, parsedBody: unknown): Promise<Request> => {
	if (request.method === 'GET' || request.method === 'HEAD') {
		return request
	}

	// Reconstructing multipart would discard its boundary-delimited body.
	if ((request.headers.get('content-type') ?? '').toLowerCase().includes('multipart/form-data')) {
		return request
	}

	const headers = new Headers(request.headers)
	headers.delete('content-length')

	let bodyText: string | undefined

	if (!request.bodyUsed) {
		try {
			bodyText = await request.text()
		} catch {
			bodyText = undefined
		}
	}

	if (bodyText === undefined) {
		bodyText = serializeBodyForForwarding(parsedBody)
		if (bodyText !== undefined && !headers.has('content-type')) {
			headers.set('content-type', 'application/json')
		}
	}

	return new Request(request.url, {
		method: request.method,
		headers,
		// An empty body is no body: a procedure without input refuses any body at all.
		body: bodyText === '' ? undefined : bodyText,
	})
}

const normalizeNsidPath = (request: Request): { request: Request; rawNsid: string; nsid: string } => {
	const url = new URL(request.url)
	const rawNsidFull = url.pathname.startsWith('/xrpc/') ? url.pathname.slice('/xrpc/'.length) : url.pathname
	const rawNsid = rawNsidFull.replace(/^\/+|\/+$/g, '')
	const nsid = NSID_ALIASES[rawNsid] ?? rawNsid

	if (nsid === rawNsid) {
		return { request, rawNsid, nsid }
	}

	url.pathname = `/xrpc/${nsid}`

	return {
		request: new Request(url.toString(), request),
		rawNsid,
		nsid,
	}
}

/**
 * The database, address service and service-JWT verifier the XRPC methods use.
 * The production set is wired in ./live; tests pass their own.
 */
export type XrpcRouteDeps = Pick<
	typeof database,
	| 'claimCustomDomain'
	| 'claimDomain'
	| 'createWebhookSecret'
	| 'deleteCustomDomain'
	| 'deleteWebhookSecret'
	| 'deleteWispDomain'
	| 'getCustomDomainInfo'
	| 'getDomainsBySite'
	| 'getDomainsForDid'
	| 'getSitesByDid'
	| 'getSitesWithDomainsForDid'
	| 'getWebhookEventHistory'
	| 'isDomainRegistered'
	| 'isSupporter'
	| 'listWebhookSecrets'
	| 'rotateWebhookSecret'
	| 'updateCustomDomainRkey'
	| 'updateCustomDomainVerification'
	| 'updateWispDomainSite'
	| 'waitForSiteCache'
> & {
	eventualRead: Pick<
		typeof database.eventualRead,
		'getDomainStatus' | 'getDomainsForDid' | 'getDomainsForSite' | 'getSitesWithDomainsForDid'
	>
	siteAddresses: Pick<
		SiteAddresses,
		'addressOf' | 'defaultClaim' | 'forgetSite' | 'read' | 'setDefaultClaim' | 'setSiteAddress' | 'sitesHost'
	>
	publishAddressesInvalidation: (did: string) => Promise<void>
	verifier: XrpcServiceJwtVerifier
	privateSites: PrivateSiteMethodDeps
	transfers: Transfers
	/** Queue the caller's sites from their public repo; see lib/public-site-records.ts. */
	syncSitesFromPublicRepo: (did: string) => Promise<BackfillResult>
	/** The Redis fences behind site.getList's needsAttention. */
	connectSiteFenceReader: () => Promise<SiteFenceReader | null>
	/** Progress of the caller's own deploys, behind site.awaitRecord. */
	deployProgress: DeployProgress
}

/**
 * How long a caller waits between site.sync calls. Each sync lists the caller's
 * repo on their PDS through us, so a client loop must not turn us into its
 * hammer; a dashboard syncing after sign-in or a deploy never notices. Per
 * process, so a fleet of N instances admits at most N syncs per window.
 */
export const SITE_SYNC_COOLDOWN_MS = 30_000

export const createXrpcRoutes = (deps: XrpcRouteDeps) => {
	const {
		claimCustomDomain,
		claimDomain,
		createWebhookSecret,
		deleteCustomDomain,
		deleteWebhookSecret,
		deleteWispDomain,
		connectSiteFenceReader,
		deployProgress,
		eventualRead,
		getCustomDomainInfo,
		getDomainsBySite,
		getDomainsForDid,
		getSitesByDid,
		getSitesWithDomainsForDid,
		getWebhookEventHistory,
		isDomainRegistered,
		isSupporter,
		listWebhookSecrets,
		publishAddressesInvalidation,
		rotateWebhookSecret,
		siteAddresses,
		syncSitesFromPublicRepo,
		transfers,
		updateCustomDomainRkey,
		updateCustomDomainVerification,
		updateWispDomainSite,
		verifier,
		waitForSiteCache,
	} = deps

	const claimWispSubdomain = async (did: DidString, input: { handle: string; siteRkey?: string }) => {
		const handle = input.handle.trim().toLowerCase()
		if (!isValidHandle(handle)) {
			invalidDomain('invalid wisp subdomain handle')
		}

		const domain = toDomain(handle)
		const existing = await isDomainRegistered(domain)
		if (existing.registered && existing.did !== did) {
			alreadyClaimed('domain is already claimed')
		}

		// A site deployed moments ago reaches the site cache through the firehose; the
		// domain's site mapping references that cache, so wait for it before claiming.
		if (input.siteRkey !== undefined && !(await waitForSiteCache(did, input.siteRkey))) {
			siteNotReady()
		}

		if (existing.registered && existing.did === did) {
			if (input.siteRkey !== undefined) {
				await updateWispDomainSite(domain, input.siteRkey, did)
				await publishDomainCacheInvalidation(domain, 'wisp')
			}

			return json({
				domain,
				kind: 'wisp',
				status: 'verified',
				siteRkey: input.siteRkey ?? existing.rkey ?? undefined,
			})
		}

		try {
			await claimDomain(did, handle, input.siteRkey)
		} catch (err) {
			const message = err instanceof Error ? err.message : ''

			if (message === 'domain_limit_reached') {
				domainLimitReached()
			}
			if (message === 'invalid_handle') {
				invalidDomain('invalid wisp subdomain handle')
			}
			if (message === 'site_not_ready') {
				siteNotReady()
			}

			alreadyClaimed('domain is already claimed')
		}

		await publishDomainCacheInvalidation(domain, 'wisp')
		await publishAddressesInvalidation(did)

		return json({
			domain,
			kind: 'wisp',
			status: 'verified',
			siteRkey: input.siteRkey,
		})
	}

	const claimCustomDomainForDid = async (did: DidString, input: { domain: string; siteRkey?: string }) => {
		const domain = normalizeDomain(input.domain)
		if (domain.length === 0) {
			invalidDomain('domain is required')
		}

		if (extractWispHandle(domain) !== null) {
			invalidDomain('wisp subdomains must be claimed via place.wisp.v2.domain.claimSubdomain')
		}

		const customError = validateCustomDomain(domain)
		if (customError !== null) {
			invalidDomain(customError)
		}

		const existing = await getCustomDomainInfo(domain)
		if (existing?.verified && existing.did !== did) {
			alreadyClaimed('domain is already claimed')
		}

		if (existing && existing.did === did) {
			if (input.siteRkey !== undefined) {
				await updateCustomDomainRkey(existing.id, input.siteRkey, did)
				await publishDomainCacheInvalidation(domain, 'custom', existing.id)
			}

			const status = existing.verified ? 'verified' : 'pendingVerification'

			return json({
				domain,
				kind: 'custom',
				status,
				siteRkey: input.siteRkey ?? existing.rkey ?? undefined,
				...buildCustomDnsInstructions(domain, did, existing.id),
			})
		}

		const challengeId = createHash('sha256').update(`${did}:${domain}`).digest('hex').substring(0, 16)

		try {
			await claimCustomDomain(did, domain, challengeId, input.siteRkey ?? null)
		} catch {
			alreadyClaimed('domain is already claimed')
		}
		await publishDomainCacheInvalidation(domain, 'custom', challengeId)

		return json({
			domain,
			kind: 'custom',
			status: 'pendingVerification',
			siteRkey: input.siteRkey,
			...buildCustomDnsInstructions(domain, did, challengeId),
		})
	}

	const mapDomainToSiteForDid = async (did: DidString, input: { domain: string; siteRkey: string }) => {
		const domain = normalizeDomain(input.domain)
		if (domain.length === 0) {
			invalidDomain('domain is required')
		}

		const siteRkey = input.siteRkey.trim()
		if (siteRkey.length === 0) {
			invalidRequest('siteRkey is required')
		}

		const sites = await getSitesByDid(did)
		const ownsSite = sites.some((entry: { rkey: string }) => entry.rkey === siteRkey)
		if (!ownsSite) {
			notFound('site not found')
		}

		const existing = await isDomainRegistered(domain)
		if (!existing.registered || existing.did !== did) {
			notFound('domain not found')
		}

		if (existing.type === 'wisp') {
			if (!(await updateWispDomainSite(domain, siteRkey, did))) notFound('domain not found')
			await publishDomainCacheInvalidation(domain, 'wisp')

			return json({
				domain,
				kind: 'wisp',
				status: 'verified',
				siteRkey,
				mapped: true,
			})
		}

		const custom = await getCustomDomainInfo(domain)
		if (!custom || custom.did !== did) {
			notFound('domain not found')
		}

		if (!(await updateCustomDomainRkey(custom.id, siteRkey, did))) notFound('domain not found')
		await publishDomainCacheInvalidation(domain, 'custom', custom.id)

		return json({
			domain,
			kind: 'custom',
			status: custom.verified ? 'verified' : 'pendingVerification',
			siteRkey,
			mapped: true,
		})
	}

	const deleteSiteForDid = async (did: DidString, input: { siteRkey: string }) => {
		const siteRkey = input.siteRkey.trim()
		if (siteRkey.length === 0) {
			invalidRequest('siteRkey is required')
		}

		// Before the lookup: a site deleted before it was ever listed still has its pin to lose.
		await siteAddresses.forgetSite(did, siteRkey)

		const sites = await getSitesByDid(did)
		const ownsSite = sites.some((entry: { rkey: string }) => entry.rkey === siteRkey)
		if (!ownsSite) {
			notFound('site not found')
		}

		const mappedDomains = await getDomainsBySite(did, siteRkey)

		const unmappedDomains: PlaceWispV2SiteDelete.UnmappedDomain[] = []

		for (const mapped of mappedDomains as Array<{
			type: 'wisp' | 'custom'
			domain: string
			id?: string
			verified?: boolean
		}>) {
			if (mapped.type === 'wisp') {
				await updateWispDomainSite(mapped.domain, null, did)
				unmappedDomains.push({ domain: mapped.domain, kind: 'wisp', status: 'verified' })
				continue
			}

			if (mapped.id) {
				await updateCustomDomainRkey(mapped.id, null, did)
				unmappedDomains.push({
					domain: mapped.domain,
					kind: 'custom',
					status: mapped.verified ? 'verified' : 'pendingVerification',
				})
			}
		}

		return json({
			siteRkey,
			deleted: true,
			unmappedDomains: unmappedDomains.sort((a, b) => a.domain.localeCompare(b.domain)),
		})
	}

	const router = new XRPCRouter()
	// Every method registered, so request logging can tell our own 404s from
	// probes for methods we never serve, and so only those verify credentials.
	const served = new Map<string, Lxm>()
	const methods: Pick<XRPCRouter, 'addQuery' | 'addProcedure'> = {
		addQuery(query, config) {
			const { nsid } = 'mainSchema' in query ? query.mainSchema : query
			served.set(nsid, nsid)
			router.addQuery(query, config)
		},
		addProcedure(procedure, config) {
			const { nsid } = 'mainSchema' in procedure ? procedure.mainSchema : procedure
			served.set(nsid, nsid)
			router.addProcedure(procedure, config)
		},
	}

	// The verified caller of each request in flight, set before the router dispatches it.
	const callers = new WeakMap<Request, XrpcCaller>()
	const callerOf = (request: Request): XrpcCaller => callers.get(request) ?? authRequired()

	const publishAcceptedTransfer = async (accepted: AcceptedTransfer): Promise<void> => {
		if (accepted.kind === 'wispDomain') {
			await publishDomainCacheInvalidation(accepted.domain, 'wisp')
			await publishAddressesInvalidation(accepted.sender)
			await publishAddressesInvalidation(accepted.recipient)
		} else if (accepted.kind === 'customDomain') {
			await publishDomainCacheInvalidation(accepted.domain, 'custom', accepted.id)
		}
	}

	registerPrivateSiteMethods({
		router: methods,
		requireDid: (request) => callerOf(request).did,
		deps: deps.privateSites,
	})

	methods.addProcedure(PlaceWispV2DomainAddSite, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			return mapDomainToSiteForDid(did, {
				domain: input.domain,
				siteRkey: input.siteRkey,
			})
		},
	})

	methods.addQuery(PlaceWispV2DomainGetStatus, {
		async handler({ params, request }) {
			const domain = normalizeDomain(params.domain)
			const auth = callers.get(request)

			if (domain.length === 0) {
				invalidDomain('domain parameter is required')
			}

			// Query-only status may use the explicitly eventual presentation replica.
			const { registration: info, customDomain } = await eventualRead.getDomainStatus(domain)
			if (!info.registered) {
				// A name nobody may claim is not free for the taking.
				const handle = extractWispHandle(domain)
				if (handle !== null && !isValidHandle(handle)) invalidDomain('invalid wisp subdomain handle')
				return json({
					domain,
					status: 'unclaimed',
				})
			}

			const kind = info.type
			const ownedByCaller = auth ? auth.did === info.did : undefined

			if (auth && ownedByCaller === false && (kind === 'wisp' || (kind === 'custom' && Boolean(info.verified)))) {
				return json({
					domain,
					kind,
					status: 'alreadyClaimed',
					verified: kind === 'custom' ? Boolean(info.verified) : true,
					siteRkey: info.rkey ?? undefined,
				})
			}

			if (kind === 'custom') {
				const verified = Boolean(customDomain?.verified)

				return json({
					domain,
					kind,
					status: verified ? 'verified' : 'pendingVerification',
					verified,
					siteRkey: info.rkey ?? undefined,
					lastCheckedAt: toIsoFromEpoch(customDomain?.last_verified_at),
				})
			}

			return json({
				domain,
				kind,
				status: 'verified',
				verified: true,
				siteRkey: info.rkey ?? undefined,
			})
		},
	})

	methods.addQuery(PlaceWispV2DomainGetList, {
		async handler({ params, request }) {
			const { did } = callerOf(request)

			// Query-only list may use the explicitly eventual presentation replica, unless the
			// caller is waiting to see its own change; addresses read the primary.
			const read = params.fresh ? getDomainsForDid : eventualRead.getDomainsForDid
			const [{ wispDomains, customDomains }, account] = await Promise.all([read(did), siteAddresses.read(did)])
			const sitesDefault = siteAddresses.defaultClaim(account)

			const domains: PlaceWispV2DomainGetList.DomainSummary[] = [
				...wispDomains.map((entry: { domain: string; rkey: string | null }) => ({
					domain: entry.domain,
					kind: 'wisp' as const,
					status: 'verified' as const,
					verified: true,
					siteRkey: entry.rkey ?? undefined,
					sitesDefault: entry.domain === sitesDefault,
					sitesHost: siteAddresses.sitesHost(entry.domain) ?? undefined,
				})),
				...customDomains.map(
					(entry: {
						id: string
						domain: string
						verified: boolean
						rkey: string | null
						created_at?: number | string | null
						last_verified_at?: number | string | null
						verify_warning?: string | null
					}) => {
						const verified = Boolean(entry.verified)
						return {
							domain: entry.domain,
							kind: 'custom' as const,
							status: verified ? ('verified' as const) : ('pendingVerification' as const),
							verified,
							siteRkey: entry.rkey ?? undefined,
							lastCheckedAt: toIsoFromEpoch(entry.last_verified_at),
							createdAt: toIsoFromEpoch(entry.created_at),
							warning: entry.verify_warning ?? undefined,
							...buildCustomDnsInstructions(entry.domain, did, entry.id),
						}
					},
				),
			].sort((a, b) => a.domain.localeCompare(b.domain))

			return json({ domains })
		},
	})

	methods.addQuery(PlaceWispV2SiteGetDomains, {
		async handler({ params }) {
			// This public query only renders mappings; it never authorizes a mutation.
			const domains = mapSiteDomains(await eventualRead.getDomainsForSite(params.did, params.rkey))
			return json({ domains })
		},
	})

	methods.addQuery(PlaceWispV2SiteGetList, {
		async handler({ params, request }) {
			const { did } = callerOf(request)

			// Query-only site listing may use the explicitly eventual presentation replica, unless
			// the caller is waiting on a deploy or delete it just made. The repository batches
			// site rows and domain badges into one read query.
			const read = params.fresh ? getSitesWithDomainsForDid : eventualRead.getSitesWithDomainsForDid
			const [listed, account] = await Promise.all([read(did), siteAddresses.read(did)])
			const sites = await flagSitesNeedingAttention(listed, connectSiteFenceReader)
			const siteSummaries = sites.map((site) => ({
				siteRkey: site.rkey,
				displayName: site.display_name ?? undefined,
				createdAt: toIsoFromEpoch(site.created_at),
				updatedAt: toIsoFromEpoch(site.updated_at),
				domains: mapSiteDomains(site.domains),
				address: siteAddressSummary(site.rkey, siteAddresses.addressOf(account, site.rkey)),
				recordCid: site.record_cid,
				needsAttention: site.needs_attention,
			}))

			return json({ sites: siteSummaries })
		},
	})

	methods.addProcedure(PlaceWispV2DomainClaimSubdomain, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			return claimWispSubdomain(did, {
				handle: input.handle,
				siteRkey: input.siteRkey,
			})
		},
	})

	methods.addProcedure(PlaceWispV2SiteSetAddress, {
		async handler({ input, request }) {
			const auth = callerOf(request)
			const address = await siteAddresses
				.setSiteAddress(auth.did, input.siteRkey, input.domain ?? null)
				.catch(rethrowAddressError)
			return json({ siteRkey: input.siteRkey, address: siteAddressSummary(input.siteRkey, address) })
		},
	})

	methods.addProcedure(PlaceWispV2DomainSetDefault, {
		async handler({ input, request }) {
			const auth = callerOf(request)
			return json(await siteAddresses.setDefaultClaim(auth.did, input.domain).catch(rethrowAddressError))
		},
	})

	methods.addProcedure(PlaceWispV2DomainClaim, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			return claimCustomDomainForDid(did, {
				domain: input.domain,
				siteRkey: input.siteRkey,
			})
		},
	})

	methods.addProcedure(PlaceWispV2DomainDelete, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			const domain = normalizeDomain(input.domain)
			if (domain.length === 0) {
				invalidDomain('domain is required')
			}

			const existing = await isDomainRegistered(domain)
			if (!existing.registered) {
				notFound()
			}

			if (existing.did !== did) {
				notFound()
			}

			if (existing.type === 'wisp') {
				if (!(await deleteWispDomain(domain, did))) notFound()
				await publishDomainCacheInvalidation(domain, 'wisp')
				await publishAddressesInvalidation(did)
			} else {
				const custom = await getCustomDomainInfo(domain)
				if (!custom || custom.did !== did) {
					notFound()
				}

				if (!(await deleteCustomDomain(custom.id, did))) notFound()
				await publishDomainCacheInvalidation(domain, 'custom', custom.id)
			}

			return json({
				domain,
				deleted: true,
			})
		},
	})

	methods.addProcedure(PlaceWispV2DomainVerify, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			const domain = normalizeDomain(input.domain)
			if (domain.length === 0) {
				invalidDomain('domain is required')
			}

			// Only custom domains require DNS verification; wisp subdomains are
			// implicitly verified, so there is nothing to check for those.
			const registered = await isDomainRegistered(domain)
			if (!registered.registered || registered.type !== 'custom') {
				notFound()
			}

			const custom = await getCustomDomainInfo(domain)
			if (!custom || custom.did !== did) {
				notFound()
			}

			const id = custom.id
			const result = await verifyCustomDomain(domain, did, id)

			await updateCustomDomainVerification(id, result.verified)
			await publishDomainCacheInvalidation(domain, 'custom', id)

			return json({
				domain,
				kind: 'custom',
				status: result.verified ? 'verified' : 'pendingVerification',
				verified: result.verified,
				error: result.verified ? undefined : result.error,
				warning: result.warning,
				txtFound: result.found?.txt?.join(', '),
				cnameFound: result.found?.cname,
			})
		},
	})

	methods.addProcedure(PlaceWispV2SiteDelete, {
		async handler({ input, request }) {
			const { did } = callerOf(request)

			return deleteSiteForDid(did, {
				siteRkey: input.siteRkey,
			})
		},
	})

	methods.addProcedure(PlaceWispV2SecretCreate, {
		async handler({ input, request }) {
			const auth = callerOf(request)
			const name = input.name
			if (!isValidWebhookSecretId(name)) invalidRequest('invalid secret name')
			if (input.token !== undefined && !isValidWebhookSecretToken(input.token)) invalidRequest('invalid secret token')
			try {
				const { token, createdAt } = await createWebhookSecret(auth.did, name, input.token)
				return json({ name, token, createdAt })
			} catch (error) {
				if (isWebhookSecretEncryptionUnavailable(error)) webhookSecretEncryptionUnavailable()
				if (error instanceof Error && error.message === 'already_exists') {
					return alreadyExists('a secret with that name already exists')
				}
				throw new XRPCError({
					status: 500,
					error: 'InternalServerError',
					message: 'webhook secret operation failed',
				})
			}
		},
	})

	methods.addQuery(PlaceWispV2SecretList, {
		async handler({ request }) {
			const auth = callerOf(request)
			// Secret metadata stays strongly consistent on the primary database.
			const secrets = await listWebhookSecrets(auth.did)
			return json({ secrets })
		},
	})

	methods.addProcedure(PlaceWispV2SecretDelete, {
		async handler({ input, request }) {
			const auth = callerOf(request)
			const name = input.name
			if (!isValidWebhookSecretId(name)) invalidRequest('invalid secret name')
			const deleted = await deleteWebhookSecret(auth.did, name)
			if (!deleted) notFound('secret not found')
			return json({})
		},
	})

	methods.addProcedure(PlaceWispV2SecretRotate, {
		async handler({ input, request }) {
			const auth = callerOf(request)
			const name = input.name
			if (!isValidWebhookSecretId(name)) invalidRequest('invalid secret name')
			if (input.token !== undefined && !isValidWebhookSecretToken(input.token)) invalidRequest('invalid secret token')
			let result: Awaited<ReturnType<typeof rotateWebhookSecret>>
			try {
				result = await rotateWebhookSecret(auth.did, name, input.token)
			} catch (error) {
				if (isWebhookSecretEncryptionUnavailable(error)) webhookSecretEncryptionUnavailable()
				throw new XRPCError({
					status: 500,
					error: 'InternalServerError',
					message: 'webhook secret operation failed',
				})
			}
			if (!result) return notFound('secret not found')
			return json({ name, token: result.token, rotatedAt: result.rotatedAt })
		},
	})

	methods.addProcedure(PlaceWispV2DomainRemoveSite, {
		async handler({ input, request }) {
			const { did } = callerOf(request)
			const domain = normalizeDomain(input.domain)
			if (domain.length === 0) invalidDomain('domain is required')

			const existing = await isDomainRegistered(domain)
			if (!existing.registered || existing.did !== did) notFound()

			if (existing.type === 'wisp') {
				if (!(await updateWispDomainSite(domain, null, did))) notFound()
				await publishDomainCacheInvalidation(domain, 'wisp')
				return json({ domain, kind: 'wisp', status: 'verified', mapped: false })
			}

			const custom = await getCustomDomainInfo(domain)
			if (!custom || custom.did !== did) notFound()
			const unmapped = await updateCustomDomainRkey(custom.id, null, did)
			if (!unmapped) notFound()
			await publishDomainCacheInvalidation(domain, 'custom', custom.id)
			return json({
				domain,
				kind: 'custom',
				status: unmapped.verified ? 'verified' : 'pendingVerification',
				mapped: false,
			})
		},
	})

	// One sync per caller per cooldown window, counted from when it started, so a
	// burst of parallel calls runs once too.
	const recentSyncs = createTtlMemoryStore<string, true>({ ttlMs: SITE_SYNC_COOLDOWN_MS, max: 10_000 })
	methods.addProcedure(PlaceWispV2SiteSync, {
		async handler({ request }) {
			const { did } = callerOf(request)
			if (recentSyncs.get(did)) {
				throw new XRPCError({
					status: 429,
					error: 'RateLimitExceeded',
					message: `sites were synced moments ago; try again in ${SITE_SYNC_COOLDOWN_MS / 1000} seconds`,
				})
			}
			recentSyncs.set(did, true)
			try {
				return json(await syncSitesFromPublicRepo(did))
			} catch (err) {
				if (err instanceof PublicRepoUnavailableError) {
					throw new XRPCError({ status: 502, error: 'UpstreamFailure', message: err.message })
				}
				throw err
			}
		},
	})

	methods.addQuery(PlaceWispV2SiteAwaitRecord, {
		async handler({ params, request, signal }) {
			const { did } = callerOf(request)
			const { uri, cid, after } = params
			// The router has checked the URI's syntax; only a fragment can still follow the record key.
			const ownSites = `at://${did}/place.wisp.fs/`
			const rkey = uri.startsWith(ownSites) ? uri.slice(ownSites.length) : ''
			if (!rkey || rkey.includes('#')) invalidRequest('uri must name one of your own place.wisp.fs records')
			// The lexicon's minimum; the generated validator does not carry it.
			if (after !== undefined && (!Number.isSafeInteger(after) || after < 0)) invalidRequest('invalid revision')

			try {
				const progress = await deployProgress.read({ did, rkey, cid }, { after, signal })
				return json({ uri, cid, ...progress }, { headers: { 'cache-control': 'no-store' } })
			} catch (err) {
				if (!(err instanceof DeployProgressError)) throw err
				const overloaded = err.kind === 'overloaded'
				throw new XRPCError({
					status: overloaded ? 429 : 503,
					error: overloaded ? 'Overloaded' : 'Unavailable',
					message: err.message,
					headers: { 'retry-after': '1' },
				})
			}
		},
	})

	methods.addQuery(PlaceWispV2AccountGetStatus, {
		async handler({ request }) {
			const { did } = callerOf(request)
			// Limits decide what the client lets the user try, so read the primary.
			const supporter = await isSupporter(did)
			return json({ did, supporter, limits: accountLimits(supporter) })
		},
	})

	methods.addQuery(PlaceWispV2WebhookListDeliveries, {
		async handler({ params, request }) {
			const { did } = callerOf(request)
			// Delivery history can contain operator-controlled URLs; it stays on the primary.
			const rows = await getWebhookEventHistory(did, params.limit)
			return json({
				deliveries: rows.map((row) => ({
					rkey: row.rkey,
					url: row.url,
					eventKind: row.event_kind,
					eventDid: lexiconDid(row.event_did),
					eventCollection: lexiconNsid(row.event_collection),
					eventRkey: row.event_rkey,
					cid: row.cid ?? undefined,
					status: row.status,
					deliveredAt: new Date(row.delivered_at).toISOString(),
				})),
			})
		},
	})

	registerTransferMethods({
		router: methods,
		requireDid: (request) => callerOf(request).did,
		transfers,
		waitForSiteCache,
		publishAccepted: publishAcceptedTransfer,
	})

	const registeredNsids = [...served.keys()]
	logger.info('[XRPC] Registered methods', { registeredNsids })
	if (isLocalDev) {
		console.log('[XRPC] Registered methods', { registeredNsids })
	}

	// Credentials are checked only for methods we serve, and a request whose
	// credentials fail verification is answered like any other refused call.
	const dispatch = async (request: Request, lxm: Lxm | undefined): Promise<Response> => {
		if (lxm !== undefined) {
			try {
				const caller = await resolveXrpcCaller(verifier, request, lxm)
				if (caller) callers.set(request, caller)
			} catch (err) {
				if (err instanceof XRPCError) return err.toResponse()
				throw err
			}
		}
		return router.fetch(request)
	}

	const handleXrpcRequest = async (request: Request, body: unknown): Promise<Response> => {
		const startedAt = Date.now()
		let xrpcRequest: Request | undefined
		let nsid = ''
		let rawNsid = ''
		let auth: XrpcCaller | undefined

		try {
			const preparedRequest = await prepareXrpcRequest(request, body)
			const normalized = normalizeNsidPath(preparedRequest)
			xrpcRequest = normalized.request
			rawNsid = normalized.rawNsid
			nsid = normalized.nsid

			const authorization = xrpcRequest.headers.get('authorization')
			const origin = xrpcRequest.headers.get('origin') ?? '-'
			const authScheme = authorization ? authorization.split(' ')[0] : '-'
			const lxm = served.get(nsid)
			if (lxm !== undefined) {
				logger.info('[XRPC] Incoming', {
					method: xrpcRequest.method,
					rawNsid,
					nsid,
					origin,
					hasAuth: Boolean(authorization),
					scheme: authScheme,
				})
			}
			if (isLocalDev) {
				console.log('[XRPC] Incoming', {
					method: xrpcRequest.method,
					rawNsid,
					nsid,
					origin,
					hasAuth: Boolean(authorization),
					scheme: authScheme,
				})
			}

			const response = await dispatch(xrpcRequest, lxm)
			auth = callers.get(xrpcRequest)

			// Relays and crawlers probe wisp.place as if it were a PDS (for example
			// com.atproto.sync.subscribeRepos). A 404 for a method we never serve is
			// expected traffic, not a failure worth a warning.
			const unservedMethod = response.status === 404 && lxm === undefined

			if (unservedMethod) {
				// Intentionally quiet; the metrics middleware still counts the 404.
			} else if (!response.ok) {
				let responseData: unknown
				try {
					responseData = await response.clone().json()
				} catch {
					responseData = await response.clone().text()
				}

				logger.warn('[XRPC] Failed', {
					method: xrpcRequest.method,
					rawNsid,
					nsid,
					status: response.status,
					did: auth?.did ?? '-',
					durationMs: Date.now() - startedAt,
					origin: xrpcRequest.headers.get('origin') ?? undefined,
					requestBodyUsed: request.bodyUsed,
					error: responseData,
				})
			} else {
				logger.info('[XRPC] Succeeded', {
					method: xrpcRequest.method,
					rawNsid,
					nsid,
					status: response.status,
					did: auth?.did ?? '-',
					durationMs: Date.now() - startedAt,
				})
			}

			return response
		} catch (err) {
			logger.error('[XRPC] Handler error', err, {
				method: xrpcRequest?.method ?? request.method,
				rawNsid: rawNsid || '-',
				nsid: nsid || '-',
				durationMs: Date.now() - startedAt,
				error: err instanceof Error ? err.message : String(err),
				origin: request.headers.get('origin') ?? undefined,
			})
			throw err
		} finally {
			if (xrpcRequest) {
				callers.delete(xrpcRequest)
			}
		}
	}

	return new Elysia()
		.all('/xrpc/:nsid', ({ body, request }) => handleXrpcRequest(request, body), { parse: 'none' })
		.all(
			'/xrpc/:nsid/',
			async ({ body, request }) => {
				const url = new URL(request.url)
				if (url.pathname.endsWith('/') && url.pathname.length > '/xrpc/'.length) {
					url.pathname = url.pathname.slice(0, -1)
				}

				const rewritten = new Request(url.toString(), request)
				return handleXrpcRequest(rewritten, body)
			},
			{ parse: 'none' },
		)
}
