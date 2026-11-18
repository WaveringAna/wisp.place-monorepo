/**
 * The API routes wired to the real database, Redis and PDS backfill. The route
 * modules take these as arguments so their tests can supply their own without
 * opening a database.
 */

import { BASE_HOST } from '@wispplace/constants'
import { publishAddressesCacheInvalidation } from '../lib/cache-invalidation'
import * as database from '../lib/db'
import { createPdsBackfill } from '../lib/pds-backfill'
import { hasLivePrivateSite } from '../lib/private-sites-db'
import { getConnectedRedisClient } from '../lib/redis'
import { createSiteAddresses } from '../lib/site-addresses'
import { createAuthRoutes } from './auth'
import { createDomainRoutes } from './domain'
import { createPreviewRoutes, httpPreviewPorts } from './previews'
import { resolvePrivateShareState } from './private-redeem'
import { createSecretRoutes } from './secret'
import { createSiteRoutes } from './site'
import { createUserRoutes } from './user'
import { createWebhookRoutes } from './webhook'

const backfillSitesFromPds = createPdsBackfill({ db: database.db, connectRedis: getConnectedRedisClient })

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
