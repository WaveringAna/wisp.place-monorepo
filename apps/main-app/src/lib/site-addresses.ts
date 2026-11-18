import {
	type AccountAddresses,
	type AccountAddressRow,
	accountAddressesFromRows,
	canonicalAddressClaim,
	claimLabel,
	defaultAddressClaim,
	isAddressPinned,
	type SitesHosts,
	siteAddressHost,
	siteOriginHost,
} from '@wispplace/constants'
import type { SQL } from 'bun'

/** Where a site answers on a wisp subdomain, as the dashboard and the XRPC lists report it. */
export type SiteAddress = {
	/** The claim, `bunny.wisp.place`. */
	domain: string
	/** `https://my-blog--bunny.sites.wisp.place/` */
	url: string
	/** False when the site follows the account default rather than a claim of its own. */
	pinned: boolean
}

export type SiteAddressErrorKind = 'invalid_domain' | 'not_found'

/** A claim the caller cannot use: malformed (`invalid_domain`) or not one of theirs (`not_found`). */
export class SiteAddressError extends Error {
	constructor(readonly kind: SiteAddressErrorKind) {
		super(kind)
	}
}

export type SiteAddressDeps = {
	sql: SQL
	/** Tells hosting this account's addresses changed; must not throw. */
	publishInvalidation: (did: string) => Promise<void>
	hosts: SitesHosts
	scheme: 'http' | 'https'
}

/**
 * Pins, defaults and the addresses they produce. Reads go to the primary: the
 * replica role is granted table by table and does not cover site_addresses, and
 * a dashboard that just moved a site has to see the move.
 */
export function createSiteAddresses({ sql, publishInvalidation, hosts, scheme }: SiteAddressDeps) {
	const claimFor = (domain: string): string => {
		const claim = domain.trim().toLowerCase().replace(/\.$/, '')
		if (claimLabel(claim, hosts.baseHost) === null) throw new SiteAddressError('invalid_domain')
		return claim
	}

	const read = async (did: string): Promise<AccountAddresses> =>
		accountAddressesFromRows(
			await sql<AccountAddressRow[]>`
				SELECT d.domain, d.sites_default, d.created_at, a.rkey AS pinned_rkey
				FROM domains d
				LEFT JOIN site_addresses a ON a.domain = d.domain AND a.did = d.did
				WHERE d.did = ${did}
			`,
		)

	const addressOf = (account: AccountAddresses, rkey: string): SiteAddress | null => {
		const domain = canonicalAddressClaim(account, rkey)
		const host = domain === null ? null : siteAddressHost(domain, rkey, hosts)
		if (domain === null || host === null) return null
		return { domain, url: `${scheme}://${host}/`, pinned: isAddressPinned(account, rkey) }
	}

	/** Pin a site to one of the caller's claims, or with `null` let it follow the default again. */
	const setSiteAddress = async (did: string, rkey: string, domain: string | null): Promise<SiteAddress | null> => {
		if (domain === null) {
			await sql`DELETE FROM site_addresses WHERE did = ${did} AND rkey = ${rkey}`
		} else {
			const claim = claimFor(domain)
			const rows = await sql`
				INSERT INTO site_addresses (did, rkey, domain)
				SELECT did, ${rkey}, domain FROM domains WHERE domain = ${claim} AND did = ${did}
				ON CONFLICT (did, rkey) DO UPDATE SET domain = EXCLUDED.domain, updated_at = EXTRACT(EPOCH FROM NOW())
				RETURNING domain
			`
			if (rows.length === 0) throw new SiteAddressError('not_found')
		}
		await publishInvalidation(did)
		return addressOf(await read(did), rkey)
	}

	/** Make one claim the default; the old default's unpinned sites move with it. */
	const setDefaultClaim = async (did: string, domain: string): Promise<{ domain: string; sitesHost: string }> => {
		const claim = claimFor(domain)
		await sql.begin(async (tx) => {
			const owned = await tx`SELECT 1 FROM domains WHERE domain = ${claim} AND did = ${did} FOR UPDATE`
			if (owned.length === 0) throw new SiteAddressError('not_found')
			// Two statements: the one-default index is checked row by row within a statement.
			await tx`UPDATE domains SET sites_default = false WHERE did = ${did} AND sites_default AND domain <> ${claim}`
			await tx`UPDATE domains SET sites_default = true WHERE domain = ${claim} AND did = ${did}`
		})
		await publishInvalidation(did)
		return { domain: claim, sitesHost: siteOriginHost(claim, hosts) ?? claim }
	}

	/** A deleted site keeps no pin, so a later site with the same rkey starts on the default. */
	const forgetSite = async (did: string, rkey: string): Promise<void> => {
		const rows = await sql`DELETE FROM site_addresses WHERE did = ${did} AND rkey = ${rkey} RETURNING rkey`
		if (rows.length > 0) await publishInvalidation(did)
	}

	return {
		read,
		addressOf,
		/** The claim unpinned sites live under, which the lists report as the account default. */
		defaultClaim: defaultAddressClaim,
		sitesHost: (domain: string) => siteOriginHost(domain, hosts),
		setSiteAddress,
		setDefaultClaim,
		forgetSite,
	}
}

export type SiteAddresses = ReturnType<typeof createSiteAddresses>
