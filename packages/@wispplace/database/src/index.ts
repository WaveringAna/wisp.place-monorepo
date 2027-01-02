/**
 * Shared database utilities for wisp.place
 *
 * This package provides database query functions that work across both
 * main-app (Bun SQL) and hosting-service (postgres) environments.
 *
 * The actual database client is passed in by the consuming application.
 */

export { CAS_SCHEMA_STATEMENTS } from './cas-schema'
export { LABELER_SCHEMA_STATEMENTS, MODERATION_SCHEMA_STATEMENTS } from './labeler-schema'
export { REPORT_KINDS, REPORT_SCHEMA_STATEMENTS, type ReportKind } from './report-schema'
export { TAKEDOWN_SCHEMA_STATEMENTS } from './takedown-schema'
// Re-export types
export type {
	AdminUser,
	CookieSecret,
	CustomDomainLookup,
	DomainLookup,
	OAuthKey,
	OAuthSession,
	OAuthState,
	SiteCache,
	SiteRecord,
	SiteSettingsCache,
	Supporter,
} from './types'
export * from './types'
