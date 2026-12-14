import type { Did } from '@atcute/lexicons'
import type { PlaceWispV2PrivateSiteList, PlaceWispV2SiteGetList } from '@wispplace/lexicons/atcute'

export interface SiteDomain {
	domain: string
	kind: 'wisp' | 'custom'
	verified: boolean
}

/** Where a site lives on one of its owner's subdomains. */
export interface SiteAddress {
	/** The wisp claim it lives under, e.g. `bunny.wisp.place`. */
	domain: string
	/** As the address column shows it: `my-blog--bunny.sites.wisp.place`. */
	text: string
	/** Chosen for this site rather than following the account default. */
	pinned: boolean
}

export interface PublicSite {
	kind: 'public'
	/** Unique across accounts and kinds: the React key, and what deploys, deletes and moves refer to. */
	key: string
	did: Did
	rkey: string
	name: string
	createdAt: number
	updatedAt: number
	domains: SiteDomain[]
	/** The manifest the listing was built from; unset on a site whose deploy has not reached the list yet. */
	recordCid?: string
	/** Written from this dashboard, and the list has not caught up yet. */
	settling?: 'deploying' | 'moving'
	/** The host could not fetch its files and serves errors for the missing ones until a redeploy. */
	needsAttention?: boolean
	/** Its address on one of the owner's subdomains; unset while the account holds none. */
	address?: SiteAddress
}

export interface PrivateSite {
	kind: 'private'
	key: string
	did: Did
	siteId: string
	name: string
	createdAt: number
	expiresAt: string | null
	expired: boolean
	shareCount: number
	/** Where it lives, as addresses are shown. Opening it goes through `privateSite.open`, not this. */
	address: string
	fileCount: number
	totalBytes: number
}

export type Site = PublicSite | PrivateSite

export const publicSiteKey = (did: string, rkey: string) => `public:${did}:${rkey}`
export const privateSiteKey = (did: string, siteId: string) => `private:${did}:${siteId}`

/** A url the way addresses are shown: no scheme, no trailing slash. */
const bareUrl = (url: string) => url.replace(/^https?:\/\//, '').replace(/\/+$/, '')

const time = (iso: string | undefined) => (iso ? Date.parse(iso) : 0) || 0

/** Custom domains first: they are what visitors are most likely to use. */
const byDomainPreference = (a: SiteDomain, b: SiteDomain) => Number(a.kind === 'wisp') - Number(b.kind === 'wisp')

export const toPublicSite = (did: Did, site: PlaceWispV2SiteGetList.SiteSummary): PublicSite => ({
	kind: 'public',
	key: publicSiteKey(did, site.siteRkey),
	did,
	rkey: site.siteRkey,
	name: site.displayName || site.siteRkey,
	createdAt: time(site.createdAt),
	updatedAt: time(site.updatedAt),
	domains: site.domains
		.map(({ domain, kind, verified }): SiteDomain => ({ domain, kind, verified }))
		.sort(byDomainPreference),
	...(site.recordCid ? { recordCid: site.recordCid } : {}),
	...(site.needsAttention ? { needsAttention: true } : {}),
	...(site.address
		? { address: { domain: site.address.domain, text: bareUrl(site.address.url), pinned: site.address.pinned } }
		: {}),
})

export const toPrivateSite = (did: Did, site: PlaceWispV2PrivateSiteList.PrivateSiteSummary): PrivateSite => ({
	kind: 'private',
	key: privateSiteKey(did, site.siteId),
	did,
	siteId: site.siteId,
	name: site.name,
	createdAt: time(site.createdAt),
	expiresAt: site.expiresAt ?? null,
	expired: site.expired,
	shareCount: site.shareCount,
	address: bareUrl(site.url ?? ''),
	fileCount: site.fileCount,
	totalBytes: site.totalBytes,
})

export const newestFirst = (a: Site, b: Site) => b.createdAt - a.createdAt

/** A pull-request preview (`pr-<sha7>`), written by `wispctl preview deploy` rather than by hand. */
export const isPreviewSite = (site: Site): boolean => site.kind === 'public' && /^pr-[0-9a-f]{7}$/.test(site.rkey)

/** Where every site answers even without a subdomain: `sites.wisp.place/alice.example/my-blog`. */
export const defaultSiteAddress = (sitesHost: string, handle: string, rkey: string) => `${sitesHost}/${handle}/${rkey}`

/**
 * What a visitor types: a mapped domain that has passed its DNS check, else the site's subdomain
 * address, else the shared sites host. A domain still waiting for DNS serves nothing yet.
 */
export const siteAddress = (site: PublicSite, handle: string, sitesHost: string) =>
	site.domains.find((domain) => domain.verified)?.domain ??
	site.address?.text ??
	defaultSiteAddress(sitesHost, handle, site.rkey)

export type SiteStatusTone = 'ok' | 'warn' | 'muted' | 'lock'

/** The status column: a just-made change first, then a site the host could not fetch, then live. */
export function siteStatus(site: Site): { tone: SiteStatusTone; label: string } {
	if (site.kind === 'private')
		return site.expired ? { tone: 'warn', label: 'expired' } : { tone: 'lock', label: 'private' }
	if (site.settling) return { tone: 'muted', label: site.settling }
	if (site.needsAttention) return { tone: 'warn', label: 'needs attention' }
	return { tone: 'ok', label: 'live' }
}
