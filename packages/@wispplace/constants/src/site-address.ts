/**
 * Site addresses: every wisp subdomain an account claims (`<label>.<BASE_HOST>`)
 * also gives that account's sites an address under `sites.<BASE_HOST>`: a site answers at
 * `<rkey>--<label>.sites.<BASE_HOST>`, so `my-blog--bunny.sites.wisp.place/`. The `--` cannot
 * occur in a claim label or a tid, which keeps the split unambiguous.
 *
 * A site has exactly one canonical address. It is the claim the owner pinned for
 * that site if they still hold it, else the account's default claim, else the
 * account's oldest claim. Every other claim of the same account, and the shared
 * `sites.<BASE_HOST>/<did-or-handle>/<rkey>/` path, redirects to it. An account
 * without claims has no address, and its sites stay on the shared path.
 *
 * Hosting, main-app and the dashboard all derive addresses from these helpers,
 * so the grammar lives in one place.
 */

/** One wisp subdomain the account holds, as stored: `bunny.wisp.place`. */
export type AddressClaim = {
	readonly domain: string
	/** The account's default for sites that have not pinned a claim. At most one claim has it. */
	readonly sitesDefault: boolean
	/** Unix seconds; orders the fallback when no claim is the default. */
	readonly createdAt: number
}

/** Everything that decides where an account's sites live. */
export type AccountAddresses = {
	readonly claims: readonly AddressClaim[]
	/** Site rkey to the claim domain the owner pinned it to. */
	readonly pins: Readonly<Record<string, string>>
}

export const NO_ADDRESSES: AccountAddresses = { claims: [], pins: {} }

/**
 * One row of the account's address query, a claim joined to each site pinned to it:
 *
 *   SELECT d.domain, d.sites_default, d.created_at, a.rkey AS pinned_rkey
 *   FROM domains d LEFT JOIN site_addresses a ON a.domain = d.domain AND a.did = d.did
 *   WHERE d.did = $did
 */
export type AccountAddressRow = {
	readonly domain: string
	readonly sites_default: boolean
	readonly created_at: number | string | null
	readonly pinned_rkey: string | null
}

/** Fold the address query's rows into one account; a claim with several pins appears once. */
export function accountAddressesFromRows(rows: readonly AccountAddressRow[]): AccountAddresses {
	const claims = new Map<string, AddressClaim>()
	const pins: Record<string, string> = {}
	for (const row of rows) {
		if (!claims.has(row.domain)) {
			claims.set(row.domain, {
				domain: row.domain,
				sitesDefault: row.sites_default === true,
				createdAt: Number(row.created_at ?? 0),
			})
		}
		if (row.pinned_rkey) pins[row.pinned_rkey] = row.domain
	}
	return { claims: [...claims.values()], pins }
}

const LABEL_PATTERN = /^[a-z0-9]+(?:-[a-z0-9]+)*$/
const MAX_LABEL_LENGTH = 63

/** The rkey's own pin; rkeys are user data, so "constructor" must not find Object.prototype's. */
const pinOf = (account: AccountAddresses, rkey: string): string | undefined =>
	Object.getOwnPropertyDescriptor(account.pins, rkey)?.value

const byAge = (a: AddressClaim, b: AddressClaim) =>
	a.createdAt - b.createdAt || (a.domain < b.domain ? -1 : a.domain > b.domain ? 1 : 0)

/** The claim the account's unpinned sites live under: the default, else the oldest; null without claims. */
export function defaultAddressClaim(account: AccountAddresses): string | null {
	const preferred = account.claims.find((claim) => claim.sitesDefault) ?? [...account.claims].sort(byAge)[0]
	return preferred?.domain ?? null
}

/** The claim domain a site answers at. A pin to a claim the account no longer holds is ignored. */
export function canonicalAddressClaim(account: AccountAddresses, rkey: string): string | null {
	const pinned = pinOf(account, rkey)
	if (pinned && account.claims.some((claim) => claim.domain === pinned)) return pinned
	return defaultAddressClaim(account)
}

/** Whether the site follows the account default rather than a claim of its own. */
export function isAddressPinned(account: AccountAddresses, rkey: string): boolean {
	const pinned = pinOf(account, rkey)
	return pinned !== undefined && account.claims.some((claim) => claim.domain === pinned)
}

/** A DNS label: what a claim label or a site's rkey must be to appear in a host name. */
const isDnsLabel = (label: string): boolean => label.length <= MAX_LABEL_LENGTH && LABEL_PATTERN.test(label)

const singleLabelUnder = (hostname: string, parent: string): string | null => {
	const suffix = `.${parent}`
	if (!hostname.endsWith(suffix)) return null
	const label = hostname.slice(0, -suffix.length)
	return isDnsLabel(label) ? label : null
}

/** `bunny.wisp.place` under `wisp.place` is `bunny`; null for anything that is not one label below it. */
export const claimLabel = (claimDomain: string, baseHost: string): string | null =>
	singleLabelUnder(claimDomain.toLowerCase(), baseHost)

/**
 * The rkey and claim label of a site address, `my-blog` and `bunny` for `my-blog--bunny.sites.wisp.place`.
 * Null for the sites apex, a label without `--`, and anything outside the sites host.
 */
export function parseSiteAddressHost(
	hostname: string,
	sharedSitesHost: string,
): { rkey: string; label: string } | null {
	const suffix = `.${sharedSitesHost}`
	if (!hostname.endsWith(suffix)) return null
	const joined = hostname.slice(0, -suffix.length)
	const split = joined.indexOf('--')
	if (split < 0) return null
	const rkey = joined.slice(0, split)
	const label = joined.slice(split + 2)
	if (!isDnsLabel(rkey) || !isDnsLabel(label) || joined.length > MAX_LABEL_LENGTH) return null
	return { rkey, label }
}

export type SitesHosts = {
	/** `wisp.place`: claims are `<label>.<baseHost>`. */
	readonly baseHost: string
	/** `sites.wisp.place`: a site's address is `<rkey>--<label>.<sharedSitesHost>/`. */
	readonly sharedSitesHost: string
}

/** The host every site of a claim answers under, `sites.wisp.place`; null when the claim is not under the base host. */
export function siteOriginHost(claimDomain: string, hosts: SitesHosts): string | null {
	const label = claimLabel(claimDomain, hosts.baseHost)
	return label === null ? null : hosts.sharedSitesHost
}

/**
 * `my-blog--bunny.sites.wisp.place` for the claim `bunny.wisp.place` and rkey `my-blog`. Null when the claim is
 * not under the base host, or the rkey and claim label do not fit one DNS label: such a site stays on the shared path.
 */
export function siteAddressHost(claimDomain: string, rkey: string, hosts: SitesHosts): string | null {
	const label = claimLabel(claimDomain, hosts.baseHost)
	if (label === null || !isDnsLabel(rkey) || `${rkey}--${label}`.length > MAX_LABEL_LENGTH) return null
	return `${rkey}--${label}.${hosts.sharedSitesHost}`
}

/** What a visitor types, without scheme: `my-blog--bunny.sites.wisp.place/`. */
export function siteAddress(claimDomain: string, rkey: string, hosts: SitesHosts): string | null {
	const host = siteAddressHost(claimDomain, rkey, hosts)
	return host === null ? null : `${host}/`
}
