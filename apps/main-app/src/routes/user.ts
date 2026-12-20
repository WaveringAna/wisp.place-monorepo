import type { NodeOAuthClient } from '@atproto/oauth-client-node'
import {
	createCachedIdentityFetcher,
	createPinnedIdentityFetcher,
	getHandleForDid,
	type IdentityGetFetcher,
} from '@wispplace/atproto-utils'
import { createLogger } from '@wispplace/observability'
import { Elysia } from 'elysia'
import type * as database from '../lib/db'
import type { BackfillSitesFromPds } from '../lib/pds-backfill'
import type { SiteAddresses } from '../lib/site-addresses'
import { flagSitesNeedingAttention, type SiteFenceReader } from '../lib/site-attention'
import { deriveAccountReads, SESSION_COOKIE_NAME } from '../lib/wisp-auth'

const logger = createLogger('main-app')
// Identity documents are remote, user-controlled data. Keep the pinned transport
// at the server boundary rather than allowing the identity helper to use global fetch.
const serverIdentityGet = createPinnedIdentityFetcher({ allowLoopback: true })
const presentationIdentityCache = createCachedIdentityFetcher(serverIdentityGet)
// Presentation may use a short stale fallback. Security and ownership callers
// receive the uncached pinned fetcher instead.
const presentationIdentityGet: IdentityGetFetcher = (url, options) =>
	presentationIdentityCache.get(url, { staleIfError: true, signal: options?.signal })

/**
 * The dashboard's reads, per request and primary, the PDS backfill behind
 * `/sync`, and the Redis fences that flag sites needing attention.
 */
export type UserRouteDeps = Pick<
	typeof database,
	'dashboardReads' | 'getDomainsForDid' | 'getSitesWithDomainsForDid'
> & {
	backfillSitesFromPds: BackfillSitesFromPds
	connectSiteFenceReader: () => Promise<SiteFenceReader | null>
	siteAddresses: Pick<SiteAddresses, 'read' | 'addressOf' | 'defaultClaim' | 'sitesHost'>
}

export const createUserRoutes =
	({
		dashboardReads,
		getDomainsForDid,
		getSitesWithDomainsForDid,
		backfillSitesFromPds,
		connectSiteFenceReader,
		siteAddresses,
	}: UserRouteDeps) =>
	(client: NodeOAuthClient, cookieSecret: string, identityGet: IdentityGetFetcher = presentationIdentityGet) =>
		new Elysia({
			prefix: '/api/user',
			cookie: {
				secrets: cookieSecret,
				sign: [SESSION_COOKIE_NAME],
			},
		})
			.derive(deriveAccountReads(client, dashboardReads, cookieSecret))
			/**
			 * GET /api/user/status
			 * Success: { did, hasSites, hasDomain, domain, sitesCount }
			 */
			.get('/status', async ({ auth, reads }) => {
				try {
					const { sites, domain } = await reads.getUserStatus(auth.did)

					return {
						did: auth.did,
						hasSites: sites.length > 0,
						hasDomain: !!domain,
						domain: domain || null,
						sitesCount: sites.length,
					}
				} catch {
					logger.error('[User] Status error')
					throw new Error('Failed to get user status')
				}
			})
			/**
			 * GET /api/user/info
			 * Success: { did, handle, isSupporter }
			 */
			.get('/info', async ({ auth, reads }) => {
				try {
					const [resolvedHandle, supporter] = await Promise.all([
						getHandleForDid(auth.did, identityGet).catch(() => {
							logger.warn('[User] Identity lookup failed')
							return null
						}),
						// This only controls the displayed badge. Domain-limit enforcement stays primary.
						reads.getSupporterStatus(auth.did),
					])
					const handle = resolvedHandle ?? 'unknown'

					logger.debug('[User] isSupporter check', { did: auth.did, supporter })

					const response = {
						did: auth.did,
						handle,
						isSupporter: supporter,
					}
					logger.debug('[User] Returning info', response)
					return response
				} catch {
					logger.error('[User] Info error')
					throw new Error('Failed to get user info')
				}
			})
			/**
			 * GET /api/user/sites
			 * Success: { sites } — each site carries its own `domains` array, so the
			 * list view needs one request rather than one per site, its `address`
			 * ({ domain, url, pinned }, null without a wisp subdomain), and
			 * `needs_attention: true` when its repairs were dead-lettered.
			 * `?fresh=1` reads the primary, for a dashboard waiting on a deploy or delete it just made:
			 * the firehose writes those, so this browser's read-your-writes cookie cannot cover them.
			 */
			.get('/sites', async ({ auth, query, reads }) => {
				try {
					const [listed, account] = await Promise.all(
						query.fresh === '1'
							? [getSitesWithDomainsForDid(auth.did), siteAddresses.read(auth.did)]
							: [reads.getSitesWithDomainsForDid(auth.did), reads.getAccountAddresses(auth.did)],
					)
					const sites = await flagSitesNeedingAttention(listed, connectSiteFenceReader)
					return { sites: sites.map((site) => ({ ...site, address: siteAddresses.addressOf(account, site.rkey) })) }
				} catch {
					logger.error('[User] Sites error')
					throw new Error('Failed to get sites')
				}
			})
			/**
			 * GET /api/user/domains
			 * Success: { wispDomains: [{ domain, rkey, sitesDefault, sitesHost }], customDomains }
			 * `sitesDefault` marks the claim the account's unpinned sites live under.
			 * `?fresh=1` reads the primary; without it the list waits for this browser's own last write.
			 */
			.get('/domains', async ({ auth, query, reads }) => {
				try {
					const [{ wispDomains, customDomains }, account] = await Promise.all(
						query.fresh === '1'
							? [getDomainsForDid(auth.did), siteAddresses.read(auth.did)]
							: [reads.getDomainsForDid(auth.did), reads.getAccountAddresses(auth.did)],
					)
					const sitesDefault = siteAddresses.defaultClaim(account)

					return {
						wispDomains: wispDomains.map((d) => ({
							domain: d.domain,
							rkey: d.rkey || null,
							sitesDefault: d.domain === sitesDefault,
							sitesHost: siteAddresses.sitesHost(d.domain),
						})),
						customDomains,
					}
				} catch {
					logger.error('[User] Domains error')
					throw new Error('Failed to get domains')
				}
			})
			/**
			 * POST /api/user/sync
			 * Queues every place.wisp.fs record on the user's PDS that site_cache is
			 * missing or holds at an older CID for the firehose revalidation worker.
			 * Success: { success: true, synced, queued, errors }
			 */
			.post('/sync', async ({ auth }) => {
				try {
					const { found, queued } = await backfillSitesFromPds(auth.did, auth.session)
					return { success: true, synced: found, queued, errors: [] }
				} catch (err) {
					logger.error('[User] Sync error', err)
					throw new Error('Failed to sync sites from your PDS')
				}
			})
			/**
			 * GET /api/user/site/:rkey/domains
			 * Success: { rkey, domains }
			 */
			.get('/site/:rkey/domains', async ({ auth, params, reads }) => {
				try {
					const { rkey } = params
					const domains = await reads.getDomainsForSite(auth.did, rkey)

					return {
						rkey,
						domains,
					}
				} catch {
					logger.error('[User] Site domains error')
					throw new Error('Failed to get domains for site')
				}
			})
