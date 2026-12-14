/**
 * Shared constants for wisp.place
 */

export { isPreviewHostname, PREVIEW_RKEY_PREFIX, type PreviewSite, parsePreviewHostname } from './preview-host'
export * from './site-address'

// Domain configuration
export const BASE_HOST =
	typeof Bun !== 'undefined' ? Bun.env.BASE_DOMAIN || 'wisp.place' : process.env.BASE_DOMAIN || 'wisp.place'

export * from './cache-events'
export * from './limits'
// AT Protocol OAuth permission sets for the place.wisp.* namespace
export * from './oauth-scopes'
export * from './redis-keepalive'
export * from './revalidate-events'
