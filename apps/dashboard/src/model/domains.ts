import type { Did } from '@atcute/lexicons'
import { siteAddressHost } from '@wispplace/constants/site-address'
import type { PlaceWispV2DomainGetList } from '@wispplace/lexicons/atcute'

export interface WispDomain {
	kind: 'wisp'
	did: Did
	/** `bunny.wisp.place` */
	domain: string
	/** The site it serves, or null while it is not mapped. */
	rkey: string | null
	/** The claim this account's sites follow unless they chose their own. */
	sitesDefault: boolean
}

export interface CustomDomain {
	kind: 'custom'
	did: Did
	domain: string
	/** Names its DNS targets (`<id>.dns.wisp.place`), and is what stays the same if the domain changes hands. */
	id: string
	rkey: string | null
	verified: boolean
	/** The TXT record that proves it belongs to this account. */
	txt: { name: string; value: string }
	cnameTarget: string
	/** What the last DNS check wanted said, such as a stray second TXT record. */
	warning?: string
}

export type Domain = WispDomain | CustomDomain

export interface AccountDomains {
	wisp: WispDomain[]
	custom: CustomDomain[]
}

/** Unique across accounts: the React key, and what an action on a row names. */
export const domainKey = (domain: Pick<Domain, 'did' | 'domain'>) => `${domain.did}:${domain.domain}`

export function toDomains(
	did: Did,
	baseHost: string,
	summaries: readonly PlaceWispV2DomainGetList.DomainSummary[],
): AccountDomains {
	const wisp: WispDomain[] = []
	const custom: CustomDomain[] = []
	for (const summary of summaries) {
		const rkey = summary.siteRkey ?? null
		if (summary.kind === 'wisp') {
			wisp.push({ kind: 'wisp', did, domain: summary.domain, rkey, sitesDefault: summary.sitesDefault === true })
			continue
		}
		const id = summary.challengeId ?? ''
		custom.push({
			kind: 'custom',
			did,
			domain: summary.domain,
			id,
			rkey,
			verified: summary.verified,
			txt: { name: summary.txtName ?? `_wisp.${summary.domain}`, value: summary.txtValue ?? did },
			cnameTarget: summary.cnameTarget ?? `${id}.dns.${baseHost}`,
			...(summary.warning ? { warning: summary.warning } : {}),
		})
	}
	return { wisp, custom }
}

/** The label of a claim, `bunny` for `bunny.wisp.place`. */
export const labelOf = (domain: string) => domain.split('.')[0] ?? domain

/** What a site's address adds after its rkey for a claim label: `--bunny.sites.wisp.place`. */
export const suffixForLabel = (label: string, sitesHost: string) => `--${label}.${sitesHost}`

/** What a site's address adds after its rkey under a claim: `--bunny.sites.wisp.place`. */
export const addressSuffix = (domain: string, sitesHost: string) => suffixForLabel(labelOf(domain), sitesHost)

/**
 * Where a site answers under a claim, `my-blog--bunny.sites.wisp.place`. Null for a name that cannot be
 * part of a host name (capitals, dots, too long for the claim): that site stays on the shared sites host.
 */
export const siteAddressUnder = (
	rkey: string,
	domain: string,
	hosts: { baseHost: string; sitesHost: string },
): string | null => siteAddressHost(domain, rkey, { baseHost: hosts.baseHost, sharedSitesHost: hosts.sitesHost })

/** The claim an account's sites follow when they have not chosen one, or undefined while it has no claims. */
export const defaultClaim = (wisp: readonly WispDomain[]): WispDomain | undefined =>
	wisp.find((domain) => domain.sitesDefault) ?? wisp[0]
