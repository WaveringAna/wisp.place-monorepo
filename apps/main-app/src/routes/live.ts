/**
 * The API routes wired to the real database, Redis and PDS backfill. The route
 * modules take these as arguments so their tests can supply their own without
 * opening a database.
 */

import { createPinnedIdentityFetcher } from '@wispplace/atproto-utils'
import { BASE_HOST } from '@wispplace/constants'
import { publishAddressesCacheInvalidation } from '../lib/cache-invalidation'
import * as database from '../lib/db'
import { verifyCustomDomain } from '../lib/dns-verify'
import { backfillThroughSession, createPdsBackfill } from '../lib/pds-backfill'
import { hasLivePrivateSite, listShares } from '../lib/private-sites-db'
import * as privateSitesService from '../lib/private-sites-service'
import { defaultPublicRepoFetchJson, publicSiteRecordPages } from '../lib/public-site-records'
import { getConnectedRedisClient } from '../lib/redis'
import { resolveServiceIdentity } from '../lib/service-did'
import { createSiteAddresses } from '../lib/site-addresses'
import { createTransfers } from '../lib/transfers'
import { createAuthRoutes } from './auth'
import { createDomainRoutes } from './domain'
import { createPreviewRoutes, httpPreviewPorts } from './previews'
import { resolvePrivateShareState } from './private-redeem'
import { createSecretRoutes } from './secret'
import { createSiteRoutes } from './site'
import { createUserRoutes } from './user'
import { createWebhookRoutes } from './webhook'
import { createXrpcRoutes } from './xrpc'
import { createXrpcServiceJwtVerifier } from './xrpc-auth'

const backfillSites = createPdsBackfill({ db: database.db, connectRedis: getConnectedRedisClient })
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
	})
