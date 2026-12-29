import type { Did } from '@atcute/lexicons'
import { hashKey } from '@tanstack/react-query'
import { isValidSiteName } from '@wispplace/site-records'
import type { Sessions } from '../accounts/types'
import { type PublicSite, publicSiteKey, type Site, type SiteDomain } from '../model/sites'
import { createQueryClient, keys } from './query'

const PREFIX = 'wisp:sites:'
const storageKey = (did: Did) => `${PREFIX}${did}`
const MAX_AGE = 24 * 60 * 60 * 1000
const MAX_CHARS = 256 * 1024
const VERSION = 1

const isDomain = (entry: SiteDomain) =>
	typeof entry?.domain === 'string' &&
	(entry.kind === 'custom' || entry.kind === 'wisp') &&
	typeof entry.verified === 'boolean'

/** Only public site fields cross the storage boundary, in either direction. */
function publicRows(did: Did, rows: unknown): PublicSite[] {
	if (!Array.isArray(rows)) return []
	const sites: PublicSite[] = []
	for (const site of rows as Site[]) {
		if (site?.kind !== 'public' || site.did !== did || site.settling) continue
		const { rkey, name, createdAt, updatedAt, domains, address, recordCid, needsAttention } = site
		if (!isValidSiteName(rkey) || typeof name !== 'string') continue
		if (!Number.isFinite(createdAt) || !Number.isFinite(updatedAt)) continue
		if (!Array.isArray(domains) || !domains.every(isDomain)) continue
		const row: PublicSite = {
			kind: 'public',
			did,
			key: publicSiteKey(did, rkey),
			rkey,
			name,
			createdAt,
			updatedAt,
			domains: domains.map(({ domain, kind, verified }) => ({ domain, kind, verified })),
		}
		if (typeof recordCid === 'string') row.recordCid = recordCid
		if (needsAttention === true) row.needsAttention = true
		if (
			typeof address?.domain === 'string' &&
			typeof address.text === 'string' &&
			typeof address.pinned === 'boolean'
		) {
			row.address = { domain: address.domain, text: address.text, pinned: address.pinned }
		}
		sites.push(row)
	}
	return sites
}

type Browser = { localStorage: Pick<Storage, 'length' | 'key' | 'getItem' | 'setItem' | 'removeItem'> }

function remove(browser: Browser, key: string) {
	try {
		browser.localStorage.removeItem(key)
	} catch {}
}

/** A session can end while the dashboard is closed. Only inspect key names outside the site cache. */
function prune(browser: Browser, active: Iterable<Did>) {
	try {
		const storage = browser.localStorage
		const keep = new Set(Array.from(active, storageKey))
		const keys = Array.from({ length: storage.length }, (_, index) => storage.key(index))
		for (const key of keys) {
			if (key?.startsWith(PREFIX) && !keep.has(key)) remove(browser, key)
		}
	} catch {}
}

function read(browser: Browser, did: Did): PublicSite[] {
	const key = storageKey(did)
	try {
		const raw = browser.localStorage.getItem(key)
		if (raw === null) return []
		const saved = raw.length <= MAX_CHARS ? JSON.parse(raw) : null
		if (saved?.version === VERSION && Number.isSafeInteger(saved.at)) {
			const age = Date.now() - saved.at
			const sites = age >= 0 && age < MAX_AGE ? publicRows(did, saved.sites) : []
			if (sites.length && sites.length === saved.sites.length) return sites
		}
	} catch {
		// An unreadable entry costs only the first render.
	}
	remove(browser, key)
	return []
}

function save(browser: Browser, did: Did, rows: unknown) {
	const key = storageKey(did)
	try {
		const sites = publicRows(did, rows)
		const raw = JSON.stringify({ version: VERSION, at: Date.now(), sites })
		if (sites.length && raw.length <= MAX_CHARS) {
			browser.localStorage.setItem(key, raw)
			return
		}
	} catch {
		// A full quota can prevent replacement but still allow removal of the older list.
	}
	remove(browser, key)
}

/** One client per page. The account store also reports expiry and sign-outs in other tabs. */
export function createBrowserQueryClient(accounts: Sessions['accounts'], browser: Browser = window) {
	const client = createQueryClient()
	let active = new Map<string, Did>()
	const refresh = () => {
		const next = new Map<string, Did>()
		for (const { did, status } of accounts.get()) {
			if (status !== 'ready') continue
			const queryKey = keys.sites(did)
			const hash = hashKey(queryKey)
			next.set(hash, did)
			if (active.has(hash)) continue
			const sites = read(browser, did)
			// Stale even on a quick reload, so the first observer refreshes the list.
			if (sites.length) client.setQueryData(queryKey, sites, { updatedAt: 0 })
		}
		for (const [hash, did] of active) {
			if (next.has(hash)) continue
			client.removeQueries({ queryKey: keys.account(did) })
			remove(browser, storageKey(did))
		}
		active = next
	}
	refresh()
	prune(browser, active.values())
	accounts.subscribe(refresh)
	client.getQueryCache().subscribe((event) => {
		if (event.type !== 'updated' || event.action.type !== 'success') return
		const did = active.get(event.query.queryHash)
		if (did) save(browser, did, event.query.state.data)
	})
	return client
}
