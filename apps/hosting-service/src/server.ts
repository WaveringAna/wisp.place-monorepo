/**
 * Main server entry point for the hosting service
 * Handles routing and request dispatching
 */

import {
	type AccountAddresses,
	canonicalAddressClaim,
	isPreviewHostname,
	parsePreviewHostname,
	parseSiteAddressHost,
	siteAddressHost,
} from '@wispplace/constants'
import { normalizeSitePath } from '@wispplace/fs-utils'
import {
	CLIENT_CLOSED_REQUEST_STATUS,
	createLogger,
	type HostingNotFoundReason,
	isClientAbort,
	metricsCollector,
} from '@wispplace/observability'
import { observabilityErrorHandler, observabilityMiddleware } from '@wispplace/observability/middleware/hono'
import { siteIdFromHostname } from '@wispplace/private-sites'
import { type Context, Hono } from 'hono'
import { cors } from 'hono/cors'
import { type CacheInvalidationHealthSnapshot, getCacheInvalidationHealthSnapshot } from './lib/cache-invalidation'
import { cache } from './lib/cache-manager'
import { getCustomDomain, getCustomDomainByHash, getSiteAddresses, getWispDomain, isSupporter } from './lib/db'
import {
	serveFileInternal,
	serveFromCache,
	serveFromCacheAtAddress,
	serveFromCacheWithRewrite,
} from './lib/file-serving'
import { takedownResponse } from './lib/moderation'
import { notFoundLog } from './lib/not-found-log'
import { privateNotFound, servePrivateSite } from './lib/private-serving'
import { decodeRequestPathname, extractHeaders, isValidRkey } from './lib/request-utils'
import { notFoundRecorder, requestVisibility, tagNotFound, tagSiteNotFound } from './lib/request-visibility'
import { recordSiteResponse } from './lib/site-metrics'
import { siteVisits } from './lib/site-visits'
import { getStorageReadHealthSnapshot, type StorageReadHealthSnapshot } from './lib/storage'
import {
	createSubscribeRepos,
	resolveSubscribeReposLimits,
	SUBSCRIBE_REPOS_PATH,
	type SubscribeRepos,
} from './lib/subscribe-repos'
import { takedowns } from './lib/takedowns'
import { isValidAtprotoIdentifier, resolveDid } from './lib/utils'

const logger = createLogger('hosting-service')

function recordPublicSiteResponse(ownerDid: string, siteRkey: string, method: string, response: Response): void {
	recordSiteResponse(ownerDid, siteRkey, method, response.status, response.headers.get('content-type'))
}

function recordPublicSiteFailure(
	ownerDid: string,
	siteRkey: string,
	method: string,
	error: unknown,
	signal: AbortSignal,
): void {
	const status = isClientAbort(error, signal) ? CLIENT_CLOSED_REQUEST_STATUS : 500
	recordSiteResponse(ownerDid, siteRkey, method, status, null)
}

function trackPublicSiteResponse(
	request: Request,
	ownerDid: string,
	siteRkey: string,
	responsePromise: Promise<Response>,
	notFoundHost?: string,
	recordVisit?: (did: string, rkey: string) => void,
): Promise<Response> {
	const { method, signal } = request
	return responsePromise
		.then((response) => {
			recordPublicSiteResponse(ownerDid, siteRkey, method, response)
			// Only reads the site answered: probes for missing paths or sites are not visits.
			if (method === 'GET' && response.status < 400) recordVisit?.(ownerDid, siteRkey)
			tagSiteNotFound(request, response, notFoundHost)
			return response
		})
		.then(
			(response) => response,
			(error) => {
				recordPublicSiteFailure(ownerDid, siteRkey, method, error, signal)
				throw error
			},
		)
}

async function resolveDidCached(identifier: string): Promise<string | null> {
	if (!isValidAtprotoIdentifier(identifier)) return null
	return cache.getOrFetch('handles', identifier, () => resolveDid(identifier), {
		cacheIf: (value) => value !== null,
	})
}

type PublicDomainMapping = {
	did: string
	rkey: string | null
}

const DEFAULT_BASE_HOST = 'wisp.place'
const HOSTNAME_PATTERN =
	/^(?=.{1,253}$)(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)*[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/

export function normalizeConfiguredHostname(value: string | undefined, fallback: string): string {
	const configured = value?.trim()
	if (!configured || /[/?#@]/.test(configured)) return fallback

	try {
		const url = new URL(`http://${configured}`)
		if (url.username || url.password || url.pathname !== '/' || url.search || url.hash) return fallback

		const hostname = url.hostname.toLowerCase().replace(/\.$/, '')
		return HOSTNAME_PATTERN.test(hostname) ? hostname : fallback
	} catch {
		return fallback
	}
}

export type HostingHostConfig = {
	/** Apex the wisp subdomains are handed out under. */
	baseHost: string
	/** `sites.{baseHost}`, where every site is addressed by `{did}/{site}`; `{rkey}--{label}.{sharedSitesHost}` are site addresses. */
	sharedSitesHost: string
	/** Apex private sites live on. Separate origin keeps tenant JS and ambient cookies isolated. */
	privateHost: string
	/** Apex previews live on, or null when previews are disabled. */
	previewHost: string | null
}

/**
 * Resolve every hostname the router branches on, from one environment object.
 *
 * The router branches on these once per request, so they are resolved once per
 * process below. This stays a pure function so tests can vary hosts without
 * mutating `process.env` ahead of an import: reading these at module scope made
 * the suite's result depend on whether the developer running it happened to have
 * a local `.env` setting BASE_HOST or PRIVATE_HOST, which CI never has.
 */
export function resolveHostConfig(env: NodeJS.ProcessEnv = process.env): HostingHostConfig {
	const baseHost = normalizeConfiguredHostname(env.BASE_HOST, DEFAULT_BASE_HOST)
	return {
		baseHost,
		sharedSitesHost: `sites.${baseHost}`,
		privateHost: normalizeConfiguredHostname(env.PRIVATE_HOST, `priv.${baseHost}`),
		// Preview deploys need a registrable domain of their own, so there is no
		// default: unset disables them.
		previewHost: normalizeConfiguredHostname(env.PREVIEW_HOST, '') || null,
	}
}

type DomainLookup = (key: string) => Promise<PublicDomainMapping | null>

/** Everything the router reaches outside itself: hosts, domain lookups, site serving and visibility sinks. */
export type HostingAppDeps = {
	hosts: HostingHostConfig
	getWispDomain: DomainLookup
	getCustomDomain: DomainLookup
	getCustomDomainByHash: DomainLookup
	/** The claims, default and pins that decide each of an account's site addresses. */
	getSiteAddresses: (did: string) => Promise<AccountAddresses>
	serveFromCache: typeof serveFromCache
	serveFromCacheWithRewrite: typeof serveFromCacheWithRewrite
	serveFromCacheAtAddress: typeof serveFromCacheAtAddress
	/** Whether the moderation labeler has taken this site or its account down. */
	isTakenDown: (did: string, rkey: string) => boolean
	/** Note a read of a public site, so background work can favour the sites visited here. */
	recordSiteVisit?: (did: string, rkey: string) => void
	metrics: Pick<typeof metricsCollector, 'recordHostingResponse' | 'recordHostingNotFound'>
	notFoundLog: Pick<typeof notFoundLog, 'record'>
	/** Answers subscribeRepos for opted-in sites on custom domains; without it the path is an ordinary site path. */
	subscribeRepos?: Pick<SubscribeRepos, 'handle'>
}

type NotFound = { reason: HostingNotFoundReason; message: string }

const CUSTOM_DOMAIN_MISSING: NotFound = {
	reason: 'unknown-custom-domain',
	message: 'Custom domain not found or not verified',
}
const SUBDOMAIN_MISSING: NotFound = { reason: 'unregistered-subdomain', message: 'Subdomain not registered' }
const DOMAIN_UNMAPPED: NotFound = { reason: 'unmapped-domain', message: 'Domain not mapped to a site' }
const PREVIEW_MISSING: NotFound = { reason: 'preview-not-found', message: 'Preview not found' }

function notFound(c: Context, { reason, message }: NotFound): Response {
	tagNotFound(c.req.raw, reason)
	return c.text(message, 404)
}

async function serveMappedPublicDomain(
	deps: HostingAppDeps,
	c: Context,
	domain: PublicDomainMapping | null,
	path: string,
	missing: NotFound,
	firehose = false,
): Promise<Response> {
	if (!domain) {
		return notFound(c, missing)
	}

	if (!domain.rkey) {
		return notFound(c, DOMAIN_UNMAPPED)
	}

	if (!isValidRkey(domain.rkey)) {
		return c.text('Invalid site configuration', 500)
	}

	if (deps.isTakenDown(domain.did, domain.rkey)) return takedownResponse(c.req.method)

	if (firehose && deps.subscribeRepos && `/${path}` === SUBSCRIBE_REPOS_PATH) {
		// Bun hands Hono its server as the env, which is what upgrades the request.
		const response = await deps.subscribeRepos.handle(c.req.raw, c.env, domain.did, domain.rkey)
		if (response) return response
	}

	const headers = extractHeaders(c.req.raw.headers)
	return trackPublicSiteResponse(
		c.req.raw,
		domain.did,
		domain.rkey,
		deps.serveFromCache(domain.did, domain.rkey, path, c.req.url, headers, {
			method: c.req.method,
			signal: c.req.raw.signal,
		}),
		undefined,
		deps.recordSiteVisit,
	)
}

/**
 * Build the constant-time hosting health response without issuing disk or S3 I/O.
 *
 * @param snapshot Cache-invalidation connection state
 * @param configured Whether Redis invalidation is configured
 * @param storageSnapshot Safe public cold-tier read-health state
 * @returns Compact liveness/readiness state
 */
export function getCacheInvalidationHealthResponse(
	snapshot: CacheInvalidationHealthSnapshot,
	configured: boolean,
	storageSnapshot: StorageReadHealthSnapshot = getStorageReadHealthSnapshot(),
) {
	const replayHealthy = snapshot.replayConnected && snapshot.replayState === 'healthy'
	// Fail closed: the live pub/sub subscriber and the replay tail must both be
	// attached before invalidation can be called healthy. Reporting 'ok' with a
	// dead subscriber hides live-path outages behind replay's fallback.
	const subscriberHealthy = snapshot.subscriberConnected
	const storageHealthy = storageSnapshot.status === 'healthy' || storageSnapshot.status === 'not-configured'

	return {
		status: (!configured || (subscriberHealthy && replayHealthy)) && storageHealthy ? 'ok' : 'degraded',
		cacheInvalidation: {
			configured,
			subscriberConnected: snapshot.subscriberConnected,
			replayConnected: snapshot.replayConnected,
			replayState: snapshot.replayState,
			retrying: snapshot.retrying,
			gapCount: snapshot.gapCount,
			lastGapAt: snapshot.lastGapAt,
			lastGapRecoveryAt: snapshot.lastGapRecoveryAt,
			subscriberRecreations: snapshot.subscriberRecreations,
		},
		storage: {
			configured: storageSnapshot.configured,
			status: storageSnapshot.status,
			breaker: storageSnapshot.breaker,
			consecutiveFailures: storageSnapshot.consecutiveFailures,
			circuitRejections: storageSnapshot.circuitRejections,
			lastSuccessAgeMs: storageSnapshot.lastSuccessAgeMs,
			lastErrorKind: storageSnapshot.lastErrorKind,
		},
	}
}

type SiteRequest = {
	url: URL
	hostname: string
	normalizedPath: string
	publicPath: string
}

type SiteRequestFailure = 'invalidUrlEncoding' | 'invalidPath'
type SiteRequestParseResult = { kind: 'valid'; request: SiteRequest } | { kind: SiteRequestFailure }

type SharedSitePath = {
	identifier: string
	site: string
	filePath: string
}

type SharedSiteError = 'invalidPathFormat' | 'invalidIdentifier' | 'siteNameRequired' | 'invalidSiteName'
type DnsHashHostname = { hash: string; baseDomain: string }

const SITE_REQUEST_ERROR_MESSAGES = {
	invalidUrlEncoding: 'Invalid URL encoding',
	invalidPath: 'Invalid path',
} satisfies Record<SiteRequestFailure, string>

const SHARED_SITE_ERROR_MESSAGES = {
	invalidPathFormat: 'Invalid path format. Expected: /identifier/sitename/path',
	invalidIdentifier: 'Invalid identifier',
	siteNameRequired: 'Site name required',
	invalidSiteName: 'Invalid site name',
} satisfies Record<SharedSiteError, string>

function parseSiteRequest(requestUrl: string): SiteRequestParseResult {
	const url = new URL(requestUrl)
	const decodedPathname = decodeRequestPathname(url.pathname)
	if (decodedPathname === null) return { kind: 'invalidUrlEncoding' }
	if (!decodedPathname.startsWith('/')) return { kind: 'invalidPath' }

	const rawPath = decodedPathname.slice(1)
	// atproto links put `at://did:…` in the path. Its empty segment can't name a file, so such a request only
	// reaches the site's _redirects rules and SPA or 404 fallbacks (see resolveFileRequest).
	const normalizedPath = normalizeSitePath(rawPath, { allowTrailingSlash: true, allowEmptySegments: true })
	if (normalizedPath === null) return { kind: 'invalidPath' }

	const publicPath = rawPath.endsWith('/') && normalizedPath ? `${normalizedPath}/` : normalizedPath
	return {
		kind: 'valid',
		request: { url, hostname: url.hostname.toLowerCase().replace(/\.$/, ''), normalizedPath, publicPath },
	}
}

function siteRequestErrorResponse(c: Context, error: SiteRequestFailure): Response {
	return c.text(SITE_REQUEST_ERROR_MESSAGES[error], 400)
}

function parseSharedSitePath(normalizedPath: string): SharedSitePath | null {
	const pathParts = normalizedPath.split('/')
	if (pathParts.length < 2) return null
	return {
		identifier: pathParts[0] ?? '',
		site: pathParts[1] ?? '',
		filePath: pathParts.slice(2).join('/'),
	}
}

function validateSharedSitePath(sitePath: SharedSitePath): SharedSiteError | null {
	if (!isValidAtprotoIdentifier(sitePath.identifier)) return 'invalidIdentifier'
	if (!sitePath.site) return 'siteNameRequired'
	if (!isValidRkey(sitePath.site)) return 'invalidSiteName'
	return null
}

function sharedSiteErrorResponse(c: Context, error: SharedSiteError): Response {
	return c.text(SHARED_SITE_ERROR_MESSAGES[error], 400)
}

function needsSharedSiteRootRedirect(request: SiteRequest, sitePath: SharedSitePath): boolean {
	return !sitePath.filePath && !request.url.pathname.endsWith('/')
}

function serveSharedSiteFile(
	deps: HostingAppDeps,
	c: Context,
	sitePath: SharedSitePath,
	did: string,
): Promise<Response> {
	logger.debug(
		`sites.wisp.place request: identifier=${sitePath.identifier}, site=${sitePath.site}, filePath=${sitePath.filePath}`,
	)
	if (deps.isTakenDown(did, sitePath.site)) return Promise.resolve(takedownResponse(c.req.method))
	const basePath = `/${sitePath.identifier}/${sitePath.site}/`
	logger.debug(`Serving with basePath: ${basePath}`)
	const headers = extractHeaders(c.req.raw.headers)
	return trackPublicSiteResponse(
		c.req.raw,
		did,
		sitePath.site,
		deps.serveFromCacheWithRewrite(did, sitePath.site, sitePath.filePath, basePath, c.req.url, headers, {
			method: c.req.method,
			signal: c.req.raw.signal,
		}),
		`${deps.hosts.sharedSitesHost}/${sitePath.identifier}/${sitePath.site}`,
		deps.recordSiteVisit,
	)
}

/** The public scheme: TLS ends at the proxy, so the URL Bun builds says http. */
function requestScheme(c: Context, request: SiteRequest): string {
	const forwarded = c.req.header('x-forwarded-proto')?.split(',')[0]?.trim().toLowerCase()
	return forwarded === 'https' || forwarded === 'http' ? forwarded : request.url.protocol.slice(0, -1)
}

/** The same request at a site address: `{addressPath}` is the path the site answers at, query kept. */
function siteAddressRedirect(c: Context, request: SiteRequest, addressHost: string, addressPath: string): Response {
	const port = request.url.port ? `:${request.url.port}` : ''
	return c.redirect(`${requestScheme(c, request)}://${addressHost}${port}${addressPath}${request.url.search}`, 308)
}

type AddressLookup = { kind: 'found'; addresses: AccountAddresses } | { kind: 'failed' }

/** The router's collaborators plus what it builds from them once per app. */
type Router = HostingAppDeps & {
	/** `getSiteAddresses` that answers a failure instead of throwing, logging each kind of failure once. */
	lookupAddresses: (did: string) => Promise<AddressLookup>
}

function createAddressLookup(getSiteAddresses: HostingAppDeps['getSiteAddresses']): Router['lookupAddresses'] {
	// A read role without SELECT on site_addresses fails every lookup the same way; one line says so.
	const loggedKinds = new Set<string>()
	return async (did) => {
		try {
			return { kind: 'found', addresses: await getSiteAddresses(did) }
		} catch (error) {
			const code = (error as { code?: unknown }).code
			const kind = typeof code === 'string' ? code : error instanceof Error ? error.name : 'unknown'
			if (!loggedKinds.has(kind)) {
				loggedKinds.add(kind)
				logger.error('Site address lookup failed', error, { errorKind: kind })
			}
			return { kind: 'failed' }
		}
	}
}

/**
 * The owner's site address for this site, when they hold a claim. Old shared links keep working by
 * redirecting there; owners without a claim, and anyone whose lookup fails, are served here as before.
 */
async function sharedSiteAddressHost(router: Router, did: string, rkey: string): Promise<string | null> {
	const lookup = await router.lookupAddresses(did)
	if (lookup.kind === 'failed') return null
	const canonical = canonicalAddressClaim(lookup.addresses, rkey)
	return canonical === null ? null : siteAddressHost(canonical, rkey, router.hosts)
}

async function serveSharedSite(deps: Router, c: Context, request: SiteRequest): Promise<Response> {
	const sitePath = parseSharedSitePath(request.normalizedPath)
	if (!sitePath) return sharedSiteErrorResponse(c, 'invalidPathFormat')

	const validationError = validateSharedSitePath(sitePath)
	if (validationError) return sharedSiteErrorResponse(c, validationError)

	const did = await resolveDidCached(sitePath.identifier)
	if (!did) return sharedSiteErrorResponse(c, 'invalidIdentifier')
	const addressHost = await sharedSiteAddressHost(deps, did, sitePath.site)
	if (addressHost !== null) {
		// The address puts the rkey in the host, so keep only what follows `/{identifier}/{rkey}`.
		const rest = request.url.pathname.split('/').slice(3).join('/')
		return siteAddressRedirect(c, request, addressHost, `/${rest}`)
	}
	if (needsSharedSiteRootRedirect(request, sitePath))
		return c.redirect(`${request.url.pathname}/${request.url.search}`, 301)
	return serveSharedSiteFile(deps, c, sitePath, did)
}

const SITE_ADDRESS_UNAVAILABLE = 'Site address temporarily unavailable'

/**
 * `{rkey}--{label}.sites.{baseHost}/{path}`: one of an owner's sites, at its own host. A site answers at
 * exactly one of its owner's claims; the others redirect there.
 */
async function serveSiteAddress(
	deps: Router,
	c: Context,
	request: SiteRequest,
	{ rkey, label }: { rkey: string; label: string },
): Promise<Response> {
	const claim = `${label}.${deps.hosts.baseHost}`
	const owner = await deps.getWispDomain(claim)
	if (!owner) return notFound(c, SUBDOMAIN_MISSING)

	const lookup = await deps.lookupAddresses(owner.did)
	// Without the owner's addresses this host cannot tell its own sites from ones that moved.
	if (lookup.kind === 'failed') {
		return c.text(SITE_ADDRESS_UNAVAILABLE, 503, { 'Cache-Control': 'no-store', 'Retry-After': '5' })
	}
	const canonical = canonicalAddressClaim(lookup.addresses, rkey)
	if (canonical !== null && canonical !== claim) {
		const canonicalHost = siteAddressHost(canonical, rkey, deps.hosts)
		if (canonicalHost !== null) return siteAddressRedirect(c, request, canonicalHost, request.url.pathname)
		// Its own claim is too long to hold this rkey, so the site lives on the shared path, not under a shorter claim.
		const sharedPath = `/${owner.did}/${rkey}${request.url.pathname}`
		return siteAddressRedirect(c, request, deps.hosts.sharedSitesHost, sharedPath)
	}

	// The trailing slash is kept, as on a mapped domain: `/docs/` asks for the directory's index, not a file named docs.
	const filePath = request.publicPath
	if (deps.isTakenDown(owner.did, rkey)) return takedownResponse(c.req.method)

	const headers = extractHeaders(c.req.raw.headers)
	return trackPublicSiteResponse(
		c.req.raw,
		owner.did,
		rkey,
		deps.serveFromCacheAtAddress(owner.did, rkey, filePath, c.req.url, headers, {
			method: c.req.method,
			signal: c.req.raw.signal,
		}),
		request.hostname,
		deps.recordSiteVisit,
	)
}

function privateSiteResponse(
	{ privateHost }: HostingHostConfig,
	c: Context,
	request: SiteRequest,
): Response | Promise<Response> | null {
	const privateSiteId = siteIdFromHostname(request.hostname, privateHost)
	if (privateSiteId !== null) return servePrivateSite(c.req.raw, privateSiteId, request.normalizedPath)
	return request.hostname === privateHost ? privateNotFound() : null
}

async function servePrivateHost(c: Context, privateResponse: Response | Promise<Response>): Promise<Response> {
	const response = await privateResponse
	if (response.status === 404) tagNotFound(c.req.raw, 'private-not-found')
	return response
}

async function servePreviewSite(
	deps: HostingAppDeps,
	c: Context,
	request: SiteRequest,
	previewHost: string,
): Promise<Response> {
	const preview = parsePreviewHostname(request.hostname, previewHost)
	if (!preview) return notFound(c, PREVIEW_MISSING)

	const owner = await deps.getWispDomain(`${preview.claim}.${deps.hosts.baseHost}`)
	if (!owner) return notFound(c, PREVIEW_MISSING)
	return serveMappedPublicDomain(deps, c, { did: owner.did, rkey: preview.rkey }, request.publicPath, PREVIEW_MISSING)
}

function parseDnsHashHostname(hostname: string): DnsHashHostname | null {
	const dnsMatch = hostname.match(/^([a-f0-9]{16})\.dns\.(.+)$/)
	if (!dnsMatch) return null
	return { hash: dnsMatch[1] ?? '', baseDomain: dnsMatch[2] ?? '' }
}

async function serveDnsHashDomain(deps: HostingAppDeps, c: Context, request: SiteRequest): Promise<Response | null> {
	const dnsHostname = parseDnsHashHostname(request.hostname)
	if (!dnsHostname) return null
	if (!dnsHostname.hash) return c.text('Invalid DNS hash', 400)
	if (dnsHostname.baseDomain !== deps.hosts.baseHost) return c.text('Invalid base domain', 400)

	const customDomain = await deps.getCustomDomainByHash(dnsHostname.hash)
	return serveMappedPublicDomain(deps, c, customDomain, request.publicPath, CUSTOM_DOMAIN_MISSING)
}

async function servePublicDomain(deps: HostingAppDeps, c: Context, request: SiteRequest): Promise<Response> {
	const dnsResponse = await serveDnsHashDomain(deps, c, request)
	if (dnsResponse) return dnsResponse

	if (request.hostname.endsWith(`.${deps.hosts.baseHost}`)) {
		const domainInfo = await deps.getWispDomain(request.hostname)
		return serveMappedPublicDomain(deps, c, domainInfo, request.publicPath, SUBDOMAIN_MISSING)
	}

	// Only a custom domain is the site's own PDS host. A relay's domain ban matches by suffix, so one ban
	// on a wisp subdomain's site would take out every site under the base host.
	const customDomain = await deps.getCustomDomain(request.hostname)
	return serveMappedPublicDomain(deps, c, customDomain, request.publicPath, CUSTOM_DOMAIN_MISSING, true)
}

function logSiteRequest(request: SiteRequest): void {
	logger.debug(`Request: hostname=${request.hostname} path=${request.publicPath}`)
}

async function routeSiteRequest(deps: Router, c: Context, request: SiteRequest): Promise<Response> {
	const { sharedSitesHost, previewHost } = deps.hosts
	logSiteRequest(request)
	const privateResponse = privateSiteResponse(deps.hosts, c, request)
	if (privateResponse) return await servePrivateHost(c, privateResponse)
	if (request.hostname === sharedSitesHost) return await serveSharedSite(deps, c, request)
	const address = parseSiteAddressHost(request.hostname, sharedSitesHost)
	if (address !== null) return await serveSiteAddress(deps, c, request, address)
	if (previewHost && isPreviewHostname(request.hostname, previewHost))
		return await servePreviewSite(deps, c, request, previewHost)
	return await servePublicDomain(deps, c, request)
}

/** Build the hosting router over its collaborators; the default export applies it to the real ones. */
export function createApp(deps: HostingAppDeps): Hono {
	const { baseHost, previewHost } = deps.hosts
	if (previewHost && (previewHost === baseHost || previewHost.endsWith(`.${baseHost}`))) {
		logger.warn(`PREVIEW_HOST ${previewHost} is under ${baseHost}; previews will share its cookie scope`)
	}

	const router: Router = { ...deps, lookupAddresses: createAddressLookup(deps.getSiteAddresses) }
	const app = new Hono()

	// Never allow cross-origin credentialed reads of private content.
	app.use(
		'*',
		cors({
			origin: '*',
			allowMethods: ['GET', 'HEAD', 'OPTIONS'],
			allowHeaders: ['Content-Type', 'Authorization'],
			exposeHeaders: [
				'Content-Length',
				'Content-Type',
				'Content-Encoding',
				'Content-Range',
				'Accept-Ranges',
				'Cache-Control',
				'ETag',
			],
			maxAge: 86400, // 24 hours
			credentials: false,
		}),
	)

	// Add observability middleware
	app.use('*', observabilityMiddleware('hosting-service'))
	app.use(
		'*',
		requestVisibility({
			recordResponse: deps.metrics.recordHostingResponse,
			recordNotFound: notFoundRecorder(deps),
		}),
	)

	// Error handler
	app.onError(observabilityErrorHandler('hosting-service'))

	app.get('/health', (c) => {
		const response = getCacheInvalidationHealthResponse(
			getCacheInvalidationHealthSnapshot(),
			Boolean(process.env.REDIS_URL),
		)
		// Fail closed: a degraded invalidation pipeline must surface as an unhealthy
		// probe (HTTP 503), not a 200 that orchestrators read as ready.
		return c.json(response, response.status === 'ok' ? 200 : 503)
	})

	// Liveness only: the process is up and serving HTTP. Dependency readiness is
	// /health, which fails closed whenever invalidation or storage is degraded.
	app.get('/live', (c) => c.json({ status: 'ok' }))

	// Main site serving route
	app.get('/*', (c) => {
		const requestResult = parseSiteRequest(c.req.url)
		if (requestResult.kind !== 'valid') return siteRequestErrorResponse(c, requestResult.kind)
		return routeSiteRequest(router, c, requestResult.request)
	})

	return app
}

export const subscribeRepos = createSubscribeRepos({
	serveFile: serveFileInternal,
	isSupporter,
	...resolveSubscribeReposLimits(process.env),
})

export default createApp({
	hosts: resolveHostConfig(),
	getWispDomain,
	getCustomDomain,
	getCustomDomainByHash,
	getSiteAddresses,
	serveFromCache,
	serveFromCacheWithRewrite,
	serveFromCacheAtAddress,
	isTakenDown: takedowns.isTakenDown,
	recordSiteVisit: siteVisits.record,
	metrics: metricsCollector,
	notFoundLog,
	subscribeRepos,
})
