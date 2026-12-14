import type { CustomDomain, WispDomain } from './domains'
import type { SiteAddress } from './sites'

/** A `place.wisp.settings` record as the dashboard reads it: every field may be missing on an old record. */
export interface SiteSettings {
	directoryListing?: boolean
	spaMode?: string
	custom404?: string
	indexFiles?: string[]
	cleanUrls?: boolean
	headers?: CustomHeader[]
}

export interface CustomHeader {
	name: string
	value: string
	path?: string
}

/** What a site with no settings record is served with. */
export const DEFAULT_SETTINGS: SiteSettings = { indexFiles: ['index.html'], cleanUrls: false, directoryListing: false }

export type RoutingMode = 'default' | 'spa' | 'directory' | 'custom404'

/** The settings form: one routing mode instead of three fields that exclude each other. */
export interface SettingsDraft {
	routing: RoutingMode
	spaFile: string
	notFoundFile: string
	indexFiles: string
	cleanUrls: boolean
	cors: boolean
	corsOrigin: string
}

const CORS_HEADER = 'access-control-allow-origin'

const isCorsHeader = (header: CustomHeader) => header.name.toLowerCase() === CORS_HEADER

const routingOf = (settings: SiteSettings): RoutingMode => {
	if (settings.spaMode) return 'spa'
	if (settings.directoryListing) return 'directory'
	if (settings.custom404) return 'custom404'
	return 'default'
}

export function toSettingsDraft(settings: SiteSettings): SettingsDraft {
	const cors = settings.headers?.find(isCorsHeader)
	return {
		routing: routingOf(settings),
		spaFile: settings.spaMode || 'index.html',
		notFoundFile: settings.custom404 || '404.html',
		indexFiles: (settings.indexFiles?.length ? settings.indexFiles : ['index.html']).join(' '),
		cleanUrls: settings.cleanUrls ?? false,
		cors: Boolean(cors),
		corsOrigin: cors?.value ?? '*',
	}
}

/**
 * Turns the form back into a settings record. Headers the dashboard does not edit (set from the
 * CLI or by hand) are carried over untouched.
 */
export function fromSettingsDraft(draft: SettingsDraft, previous: SiteSettings): SiteSettings {
	const headers = [
		...(previous.headers ?? []).filter((header) => !isCorsHeader(header)),
		...(draft.cors ? [{ name: 'Access-Control-Allow-Origin', value: draft.corsOrigin.trim() || '*' }] : []),
	]
	const indexFiles = draft.indexFiles.split(/[\s,]+/).filter(Boolean)
	return {
		directoryListing: draft.routing === 'directory',
		cleanUrls: draft.cleanUrls,
		indexFiles: indexFiles.length ? indexFiles : ['index.html'],
		...(draft.routing === 'spa' ? { spaMode: draft.spaFile.trim() || 'index.html' } : {}),
		...(draft.routing === 'custom404' ? { custom404: draft.notFoundFile.trim() || '404.html' } : {}),
		...(headers.length ? { headers } : {}),
	}
}

/**
 * What to ask for when a site's address is set to `picked`: a claim to pin it to, null to follow
 * the account default again, or undefined when nothing changes. Picking the default never pins, and a
 * site left where it is keeps its pin even when that claim is the default.
 */
export function addressChange(
	current: Pick<SiteAddress, 'domain' | 'pinned'>,
	picked: string,
	accountDefault: string,
): string | null | undefined {
	if (picked === current.domain) return undefined
	return picked === accountDefault ? null : picked
}

/** A domain the site could be served at: a claim, or a custom domain once it is verified. */
export interface DomainChoice {
	domain: string
	kind: 'wisp' | 'custom'
	/** The other site it serves now, which choosing it here would take it from. */
	elsewhere: string | null
}

export const domainChoices = (
	rkey: string,
	wisp: readonly WispDomain[],
	custom: readonly CustomDomain[],
): DomainChoice[] =>
	[...wisp, ...custom.filter((domain) => domain.verified)].map((domain) => ({
		domain: domain.domain,
		kind: domain.kind,
		elsewhere: domain.rkey !== null && domain.rkey !== rkey ? domain.rkey : null,
	}))

/** The domains that serve a site now. */
export const mappedDomains = (
	rkey: string,
	wisp: readonly WispDomain[],
	custom: readonly CustomDomain[],
): Set<string> => new Set([...wisp, ...custom].filter((domain) => domain.rkey === rkey).map((domain) => domain.domain))

/** The domains to point at the site and the ones to release, given the current and wanted mappings. */
export function domainMappingChanges(current: ReadonlySet<string>, wanted: ReadonlySet<string>) {
	return {
		map: [...wanted].filter((domain) => !current.has(domain)),
		unmap: [...current].filter((domain) => !wanted.has(domain)),
	}
}
