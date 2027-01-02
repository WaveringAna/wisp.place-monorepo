import type postgres from 'postgres'

/**
 * Finds the site a reported link names, from the database alone: a reported link is never fetched.
 * The address forms are hosting's (services-rs/hosting-service/src/hosts.rs).
 */

const DID = /^did:(?:plc:[a-z2-7]{24}|web:[a-zA-Z0-9.%-]+)$/
const PREVIEW_LABEL = /^(pr-[0-9a-f]{7})-(.+)$/
const DNS_HASH = /^[0-9a-f]{16}$/

export type LinkTarget =
	/** `sites.<base>/<handle or DID>/<site>/…`, or an at:// URI. `rkey` is null when only the account is named. */
	| { by: 'owner'; owner: string; rkey: string | null; path: string }
	/** A claim's own site, or with `rkey` another site of the claim's owner. */
	| { by: 'claim'; domain: string; rkey: string | null; path: string }
	| { by: 'custom'; domain: string; path: string }
	| { by: 'hash'; hash: string; path: string }

/** A site, or its account when `rkey` is null, and the file the link asks for. */
export type NamedSite = { did: string; rkey: string | null; path: string }

function decoded(path: string): string {
	try {
		return decodeURIComponent(path)
	} catch {
		return path
	}
}

/** What a typed link points at, or null when it is no link. The scheme may be missing. */
export function parseLink(text: string, baseHost = 'wisp.place'): LinkTarget | null {
	const typed = text.trim()
	if (DID.test(typed)) return { by: 'owner', owner: typed, rkey: null, path: '' }
	const record = /^at:\/\/([^/\s]+)(?:\/place\.wisp\.fs\/([^/\s]+))?/.exec(typed)
	if (record) return { by: 'owner', owner: record[1]!.replace(/^@/, ''), rkey: record[2] ?? null, path: '' }

	let url: URL
	try {
		url = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(typed) ? typed : `https://${typed}`)
	} catch {
		return null
	}
	const host = url.hostname.replace(/\.$/, '')
	if (!/^https?:$/.test(url.protocol) || !host.includes('.')) return null
	const path = decoded(url.pathname.slice(1))
	// Nothing is stored under it, and postgres refuses it.
	if (path.includes('\0')) return null

	const shared = `sites.${baseHost}`
	if (host === shared) {
		const [owner, rkey, ...rest] = path.split('/')
		return owner ? { by: 'owner', owner, rkey: rkey || null, path: rest.join('/') } : null
	}
	if (host.endsWith(`.${shared}`)) {
		const [rkey, label, more] = host.slice(0, -shared.length - 1).split('--')
		return rkey && label && more === undefined ? { by: 'claim', domain: `${label}.${baseHost}`, rkey, path } : null
	}
	const [first = '', ...parents] = host.split('.')
	if (DNS_HASH.test(first) && parents.join('.') === `dns.${baseHost}`) return { by: 'hash', hash: first, path }
	const preview = PREVIEW_LABEL.exec(first)
	if (preview) return { by: 'claim', domain: `${preview[2]}.${baseHost}`, rkey: preview[1]!, path }
	return host.endsWith(`.${baseHost}`)
		? { by: 'claim', domain: host, rkey: null, path }
		: { by: 'custom', domain: host, path }
}

type Mapping = { did: string; rkey: string | null }

async function mappingOf(sql: postgres.Sql, target: LinkTarget): Promise<Mapping | null> {
	switch (target.by) {
		case 'owner': {
			if (DID.test(target.owner)) return { did: target.owner, rkey: target.rkey }
			const [row] = await sql<{ did: string }[]>`
				SELECT did FROM moderation_sites WHERE lower(handle) = ${target.owner.toLowerCase()}
				ORDER BY updated DESC LIMIT 1`
			return row ? { did: row.did, rkey: target.rkey } : null
		}
		case 'claim': {
			const [row] = await sql<Mapping[]>`SELECT did, rkey FROM domains WHERE domain = ${target.domain}`
			return row ? { did: row.did, rkey: target.rkey ?? row.rkey } : null
		}
		case 'custom': {
			const [row] = await sql<Mapping[]>`
				SELECT did, rkey FROM custom_domains WHERE domain = ${target.domain} AND verified`
			return row ?? null
		}
		case 'hash': {
			const [row] = await sql<Mapping[]>`SELECT did, rkey FROM custom_domains WHERE id = ${target.hash}`
			return row ?? null
		}
	}
}

/** The site a link names, or null. A domain that was just unmapped still names the site it last had. */
export async function findNamedSite(sql: postgres.Sql, link: string): Promise<NamedSite | null> {
	const target = parseLink(link)
	if (!target) return null
	const mapping = await mappingOf(sql, target)
	if (mapping?.rkey) return { ...mapping, path: target.path }
	if ((target.by === 'claim' && !target.rkey) || target.by === 'custom') {
		const [last] = await sql<Mapping[]>`
			SELECT did, rkey FROM moderation_sites WHERE ${target.domain} = ANY(domains) ORDER BY updated DESC LIMIT 1`
		if (last) return { ...last, path: target.path }
	}
	return mapping && { ...mapping, path: target.path }
}
