/**
 * The API routes wired to the real database, Redis and PDS backfill. The route
 * modules take these as arguments so their tests can supply their own without
 * opening a database.
 */

import {
	createPinnedIdentityFetcher,
	isIdentityLoopbackDevelopmentAllowed,
	resolveLabelerDid,
} from '@wispplace/atproto-utils'
import { BASE_HOST, DEFAULT_CACHE_INVALIDATION_STREAM } from '@wispplace/constants'
import { publishAddressesCacheInvalidation } from '../lib/cache-invalidation'
import { createDashboardAssertions } from '../lib/dashboard-assertion'
import { joseAssertionKeyset } from '../lib/dashboard-assertion-keys'
import { dashboardAssertionEndpoint, dashboardClientId, dashboardOrigin } from '../lib/dashboard-config'
import { createDashboardSessionKeyStore } from '../lib/dashboard-session-keys'
import * as database from '../lib/db'
import { createDeployProgress, createDeployStateReader, resolveDeployEdges } from '../lib/deploy-progress'
import { verifyCustomDomain } from '../lib/dns-verify'
import { logger } from '../lib/logger'
import { getCurrentKeys } from '../lib/oauth-client'
import { backfillThroughSession, createPdsBackfill } from '../lib/pds-backfill'
import { hasLivePrivateSite, listShares } from '../lib/private-sites-db'
import * as privateSitesService from '../lib/private-sites-service'
import { defaultPublicRepoFetchJson, publicSiteRecordPages } from '../lib/public-site-records'
import { publicUploadSourceKey } from '../lib/public-upload-gate'
import { getConnectedRedisClient } from '../lib/redis'
import { createReportStore } from '../lib/reports'
import { resolveServiceIdentity } from '../lib/service-did'
import { createSiteAddresses } from '../lib/site-addresses'
import { createTransfers } from '../lib/transfers'
import { createAuthRoutes } from './auth'
import { createDashboardAssertionRoutes } from './dashboard-assertion'
import { createDomainRoutes } from './domain'
import { createPreviewRoutes, httpPreviewPorts } from './previews'
import { resolvePrivateShareState } from './private-redeem'
import { createReportRoutes } from './report'
import { createSecretRoutes } from './secret'
import { createSiteRoutes } from './site'
import { createUserRoutes } from './user'
import { createWebhookRoutes } from './webhook'
import { createXrpcRoutes } from './xrpc'
import { createXrpcServiceJwtVerifier } from './xrpc-auth'

const backfillSites = createPdsBackfill({
	db: database.db,
	connectRedis: getConnectedRedisClient,
	labelerDid: resolveLabelerDid(process.env),
})
const backfillSitesFromPds = backfillThroughSession(backfillSites)
// The XRPC router holds no session for the caller: it lists their public repo,
// reaching the DID document and the PDS through SSRF-safe fetchers.
const xrpcIdentityGet = createPinnedIdentityFetcher({ allowLoopback: true })
const syncSitesFromPublicRepo = (did: string) =>
	backfillSites(did, publicSiteRecordPages({ identityGet: xrpcIdentityGet, fetchJson: defaultPublicRepoFetchJson }))

// LOCAL_DEV, not NODE_ENV: bun inlines NODE_ENV into the production binary at build time.
export const siteAddresses = createSiteAddresses({
	sql: database.db,
	publishInvalidation: publishAddressesCacheInvalidation,
	hosts: { baseHost: BASE_HOST, sharedSitesHost: `sites.${BASE_HOST}` },
	scheme: process.env.LOCAL_DEV === 'true' ? 'http' : 'https',
})

export const authRoutes = createAuthRoutes({ ...database, backfillSitesFromPds, resolvePrivateShareState })
export const domainRoutes = createDomainRoutes({
	...database,
	hasLivePrivateSite,
	siteAddresses,
	publishAddressesInvalidation: publishAddressesCacheInvalidation,
})
export const siteRoutes = createSiteRoutes({ siteAddresses })
export const userRoutes = createUserRoutes({
	...database,
	backfillSitesFromPds,
	connectSiteFenceReader: getConnectedRedisClient,
	siteAddresses,
})
export const webhookRoutes = createWebhookRoutes(database)
export const secretRoutes = createSecretRoutes(database)
export const previewRoutes = createPreviewRoutes(httpPreviewPorts(database))
export const reportRoutes = createReportRoutes({
	page: () => Bun.file('./apps/main-app/public/report.html').text(),
	save: createReportStore(database.db),
	clientAddress: publicUploadSourceKey,
})

/** The DID and service entries this deployment publishes; did.json and service-JWT audiences both follow it. */
export const xrpcService = resolveServiceIdentity(Bun.env)
export const xrpcRoutes = () =>
	createXrpcRoutes({
		...database,
		siteAddresses,
		publishAddressesInvalidation: publishAddressesCacheInvalidation,
		verifier: createXrpcServiceJwtVerifier(xrpcService),
		privateSites: { ...privateSitesService, listShares },
		transfers: createTransfers({ sql: database.db, verifyCustomDomain }),
		syncSitesFromPublicRepo,
		connectSiteFenceReader: getConnectedRedisClient,
		deployProgress: createDeployProgress(
			createDeployStateReader({
				connectRedis: getConnectedRedisClient,
				isSiteRecordCurrent: database.isSiteRecordCurrent,
				stream: Bun.env.WISP_CACHE_INVALIDATION_STREAM || DEFAULT_CACHE_INVALIDATION_STREAM,
				edges: resolveDeployEdges(Bun.env.WISP_DEPLOY_EDGES),
			}),
		),
	})

/** The dashboard's client assertion backend; nothing answers there where the client is public. */
export const dashboardAssertionRoutes = () => {
	const endpoint = dashboardAssertionEndpoint(Bun.env)
	return createDashboardAssertionRoutes({
		assertions: endpoint
			? createDashboardAssertions({
					clientId: dashboardClientId(Bun.env),
					endpoint,
					origin: dashboardOrigin(Bun.env),
					keys: joseAssertionKeyset(getCurrentKeys),
					store: createDashboardSessionKeyStore(database.db),
					allowLoopbackAudience: isIdentityLoopbackDevelopmentAllowed(),
					warn: (message) => logger.warn(message),
				})
			: null,
		clientAddress: publicUploadSourceKey,
		secureCookie: Bun.env.LOCAL_DEV !== 'true',
	})
}
