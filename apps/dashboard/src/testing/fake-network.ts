import type { FetchHandler } from '@atcute/client'
import type { Did } from '@atcute/lexicons'
import { computeCIDFromDigest } from '@wispplace/atproto-utils/blob-ref'
import {
	type AccountAddresses,
	canonicalAddressClaim,
	defaultAddressClaim,
	isAddressPinned,
	siteAddressHost,
	siteOriginHost,
} from '@wispplace/constants/site-address'
import type { ScopeAddOn } from '../accounts/add-ons'
import { type Account, SessionExpiredError, type Sessions } from '../accounts/types'
import { createStore } from '../store'

/**
 * An in-memory stand-in for the network the dashboard talks to: each account's PDS (records and
 * blobs) and wisp behind the PDS proxy. It answers through the same FetchHandler seam the real
 * sessions use, so everything above the wire (clients, models, queries, screens) runs unchanged.
 * Tests assert on its state; the demo build renders the whole app on it.
 */

export class FakeXrpcError extends Error {
	constructor(
		readonly status: number,
		readonly error: string,
		message?: string,
	) {
		super(message ?? error)
	}
}

const notFound = (message: string): never => {
	throw new FakeXrpcError(404, 'NotFound', message)
}

interface StoredRecord {
	writtenAt?: number
	cid: string
	value: Record<string, unknown>
}

interface StoredBlob {
	bytes: Uint8Array
	mimeType: string
}

interface WispDomainRow {
	did: Did
	siteRkey: string | null
	sitesDefault: boolean
	createdAt: number
}

interface CustomDomainRow {
	did: Did
	id: string
	siteRkey: string | null
	verified: boolean
	createdAt: number
	lastCheckedAt: number | null
	/** The DIDs its `_wisp` TXT records name, as a DNS lookup would find them. Defaults to its owner alone. */
	txt?: Did[]
}

interface OfferRow {
	subject: { $type: string; domain?: string; siteId?: string }
	sender: Did
	recipient: Did
	createdAt: number
}

interface PrivateSiteRow {
	did: Did
	name: string
	fileCount: number
	totalBytes: number
	createdAt: number
	expiresAt: number | null
	shareCount: number
}

/** A link that lets someone else open a private site. */
interface ShareRow {
	siteId: string
	shareId: string
	tokenPrefix: string
	label?: string
	audienceDid?: Did
	createdAt: number
	expiresAt: number | null
	revokedAt: number | null
	lastUsedAt: number | null
}

interface SecretRow {
	token: string
	createdAt: number
	lastRotatedAt: number | null
}

/** One delivery the webhook service recorded for the account, as listDeliveries reports it. */
export interface DeliveryRow {
	rkey: string
	url: string
	eventKind: 'create' | 'update' | 'delete'
	eventDid: Did
	eventCollection: string
	eventRkey: string
	status: 'ok' | 'failed'
	deliveredAt: number
}

/** What wisp knows about a site beyond its record: when it saw it, and whether fetching it failed. */
interface SiteCacheRow {
	createdAt: number
	updatedAt: number
	recordCid: string
	needsAttention: boolean
}

export interface FakeAccountSeed {
	did: Did
	handle: string
	displayName?: string
	avatar?: string
	supporter?: boolean
	/** Signed in from the start. Others can be signed in through `sessions.signIn(handle)`. */
	signedIn?: boolean
	/** Its sign-in has run out: listed, but every request fails until it signs in again. */
	expired?: boolean
	/** Origin of its PDS, for display. */
	pds?: string
	/** Add-on permissions its sign-in already holds. */
	addOns?: readonly ScopeAddOn[]
}

export interface FakeNetworkOptions {
	baseHost?: string
	/** Milliseconds every request takes, or a range to pick from; 0 answers on the next tick. */
	latency?: number | readonly [number, number]
	/** How long wisp takes to list a manifest written to a PDS, as the firehose would. 0 lists it at once. */
	listingDelay?: number
	/** How long wisp takes to put a manifest written to a PDS live on every edge. 0 is at once. */
	rolloutTime?: number
	/** Most wisp subdomains an account that is not a supporter may hold. */
	freeSubdomains?: number
	/** The largest blob a PDS takes, in bytes; a larger one is refused the way a PDS refuses it. */
	blobLimit?: number
	now?: () => number
}

const FS = 'place.wisp.fs'
const SUBFS = 'place.wisp.subfs'
/** The stages a rollout goes through before it is live. */
const ROLLOUT_STEPS = 6
const OFFER_LIFETIME_MS = 7 * 24 * 60 * 60 * 1000

const sha256 = async (bytes: Uint8Array) =>
	new Uint8Array(await crypto.subtle.digest('SHA-256', bytes as Uint8Array<ArrayBuffer>))

/** The set filed under `key`, made on first use. */
function entryOfSet<K, V>(sets: Map<K, Set<V>>, key: K): Set<V> {
	const existing = sets.get(key)
	if (existing) return existing
	const made = new Set<V>()
	sets.set(key, made)
	return made
}

/** The map filed under `key`, made on first use. */
function entryOf<K, IK, IV>(maps: Map<K, Map<IK, IV>>, key: K): Map<IK, IV> {
	const existing = maps.get(key)
	if (existing) return existing
	const made = new Map<IK, IV>()
	maps.set(key, made)
	return made
}

/** The key an offer is filed under: one live offer per subject. */
const subjectKey = (subject: OfferRow['subject']) => subject.domain ?? `site:${subject.siteId}`

export function createFakeNetwork(seeds: readonly FakeAccountSeed[], options: FakeNetworkOptions = {}) {
	const baseHost = options.baseHost ?? 'wisp.place'
	const freeSubdomains = options.freeSubdomains ?? 3
	const sitesHost = `sites.${baseHost}`
	const hosts = { baseHost, sharedSitesHost: sitesHost }
	const now = options.now ?? Date.now
	let serial = 0
	const nextCid = () => `bafyreifake${(++serial).toString(36).padStart(8, '0')}`

	const directory = new Map<Did, FakeAccountSeed>(seeds.map((seed) => [seed.did, seed]))
	const repos = new Map<Did, Map<string, Map<string, StoredRecord>>>()
	const blobs = new Map<Did, Map<string, StoredBlob>>()
	const siteCache = new Map<Did, Map<string, SiteCacheRow>>()
	const wispDomains = new Map<string, WispDomainRow>()
	const customDomains = new Map<string, CustomDomainRow>()
	const pins = new Map<Did, Map<string, string>>()
	const privateSites = new Map<string, PrivateSiteRow>()
	const shares = new Map<string, ShareRow>()
	const granted = new Map<Did, Set<ScopeAddOn>>(seeds.map((seed) => [seed.did, new Set(seed.addOns)]))
	/** What each domain delegates to, as live dns would answer. */
	const nameservers = new Map<string, string[]>()
	const offers = new Map<string, OfferRow>()
	const secrets = new Map<Did, Map<string, SecretRow>>()
	const deliveries = new Map<Did, DeliveryRow[]>()
	const dead = new Set<Did>(seeds.filter((seed) => seed.expired).map((seed) => seed.did))

	const collection = (did: Did, name: string) => entryOf(entryOf(repos, did), name)
	const cacheOf = (did: Did) => entryOf(siteCache, did)
	const blobsOf = (did: Did) => entryOf(blobs, did)
	const storeBlob = async (did: Did, bytes: Uint8Array, mimeType: string) => {
		const cid = computeCIDFromDigest(await sha256(bytes))
		blobsOf(did).set(cid, { bytes, mimeType })
		return { $type: 'blob' as const, ref: { $link: cid }, mimeType, size: bytes.byteLength }
	}
	const subdomainLimit = (did: Did) => (directory.get(did)?.supporter ? null : freeSubdomains)
	const heldSubdomains = (did: Did) => [...wispDomains.values()].filter((row) => row.did === did).length
	const ownedWisp = (did: Did, domain: string) => {
		const row = wispDomains.get(domain)
		return row?.did === did ? row : notFound('domain not found')
	}
	const ownedCustom = (did: Did, domain: string) => {
		const row = customDomains.get(domain)
		return row?.did === did ? row : notFound('domain not found')
	}
	const customSummary = (domain: string, row: CustomDomainRow) => ({
		domain,
		kind: 'custom' as const,
		status: row.verified ? ('verified' as const) : ('pendingVerification' as const),
		verified: row.verified,
		siteRkey: row.siteRkey ?? undefined,
		lastCheckedAt: row.lastCheckedAt === null ? undefined : new Date(row.lastCheckedAt).toISOString(),
		challengeId: row.id,
		txtName: `_wisp.${domain}`,
		txtValue: row.did,
		cnameTarget: `${row.id}.dns.${baseHost}`,
		createdAt: new Date(row.createdAt).toISOString(),
	})

	const addresses = (did: Did): AccountAddresses => ({
		claims: [...wispDomains].flatMap(([domain, row]) =>
			row.did === did ? [{ domain, sitesDefault: row.sitesDefault, createdAt: row.createdAt / 1000 }] : [],
		),
		pins: Object.fromEntries(pins.get(did) ?? []),
	})

	const domainsOfSite = (did: Did, rkey: string) => [
		...[...wispDomains].flatMap(([domain, row]) =>
			row.did === did && row.siteRkey === rkey
				? [{ domain, kind: 'wisp' as const, status: 'verified' as const, verified: true }]
				: [],
		),
		...[...customDomains].flatMap(([domain, row]) =>
			row.did === did && row.siteRkey === rkey
				? [
						{
							domain,
							kind: 'custom' as const,
							status: row.verified ? ('verified' as const) : ('pendingVerification' as const),
							verified: row.verified,
						},
					]
				: [],
		),
	]

	/** What the firehose does: wisp notices a manifest write, a little later, and lists the site. */
	const observeSite = (did: Did, rkey: string, cid: string | null) => {
		const list = () => {
			const cache = cacheOf(did)
			// The record changed again while this event was on its way; the later event is the one that counts.
			if ((collection(did, FS).get(rkey)?.cid ?? null) !== cid) return
			if (cid === null) {
				cache.delete(rkey)
				return
			}
			const seen = cache.get(rkey)
			cache.set(rkey, { createdAt: seen?.createdAt ?? now(), updatedAt: now(), recordCid: cid, needsAttention: false })
		}
		if (options.listingDelay) setTimeout(list, options.listingDelay)
		else list()
	}

	/** How far a manifest is on its way to being served, by how long ago it was written. */
	const rolloutOf = (did: Did, rkey: string, cid: string) => {
		const record = collection(did, FS).get(rkey)
		if (record?.cid !== cid) return { status: 'superseded', revision: ROLLOUT_STEPS + 1 }
		const { rolloutTime = 0 } = options
		const elapsed = now() - (record.writtenAt ?? 0)
		const step = elapsed >= rolloutTime ? ROLLOUT_STEPS : Math.floor((elapsed / rolloutTime) * ROLLOUT_STEPS)
		const filesTotal = Number(record.value.fileCount ?? 0)
		if (step === 0) return { status: 'waiting', revision: step }
		if (step < ROLLOUT_STEPS - 1) {
			const filesCompleted = Math.floor((filesTotal * step) / (ROLLOUT_STEPS - 1))
			return { status: 'processing', revision: step, filesCompleted, filesTotal }
		}
		if (step < ROLLOUT_STEPS) return { status: 'propagating', revision: step, pendingEdges: ['fra'] }
		return { status: 'live', revision: step, filesCompleted: filesTotal, filesTotal, pendingEdges: [] }
	}

	// ── The account's own server ─────────────────────────────────────────────

	type Method = (did: Did, params: URLSearchParams, body: any) => unknown

	const pds: Record<string, Method> = {
		'com.atproto.repo.uploadBlob': async (did, _, body: Blob) => {
			if (options.blobLimit !== undefined && body.size > options.blobLimit) {
				throw new FakeXrpcError(413, 'PayloadTooLarge', 'request entity too large')
			}
			return {
				blob: await storeBlob(did, new Uint8Array(await body.arrayBuffer()), body.type || 'application/octet-stream'),
			}
		},
		'com.atproto.sync.getBlob': (_, params) => {
			const blob = blobsOf(params.get('did') as Did).get(params.get('cid') ?? '')
			if (!blob) throw new FakeXrpcError(400, 'BlobNotFound', 'Blob not found')
			return new Response(blob.bytes as Uint8Array<ArrayBuffer>, { headers: { 'content-type': blob.mimeType } })
		},
		'com.atproto.repo.describeRepo': (_, params) => {
			const repo = params.get('repo') as Did
			const account = directory.get(repo) ?? notFound('repo not found')
			return { did: repo, handle: account.handle, handleIsCorrect: true, collections: [], didDoc: {} }
		},
		'com.atproto.repo.getRecord': (_, params) => {
			const record = collection(params.get('repo') as Did, params.get('collection') ?? '').get(params.get('rkey') ?? '')
			if (!record) throw new FakeXrpcError(400, 'RecordNotFound', 'Could not locate record')
			return {
				uri: `at://${params.get('repo')}/${params.get('collection')}/${params.get('rkey')}`,
				cid: record.cid,
				value: record.value,
			}
		},
		'com.atproto.repo.listRecords': (_, params) => {
			const repo = params.get('repo') as Did
			const name = params.get('collection') ?? ''
			const records = [...collection(repo, name)].map(([rkey, record]) => ({
				uri: `at://${repo}/${name}/${rkey}`,
				cid: record.cid,
				value: record.value,
			}))
			return { records: records.slice(0, Number(params.get('limit') ?? 50)) }
		},
		'com.atproto.repo.putRecord': (did, _, body) => {
			if (body.repo !== did) throw new FakeXrpcError(401, 'AuthenticationRequired')
			const records = collection(did, body.collection)
			const existing = records.get(body.rkey)
			// `swapRecord: null` means "must not exist yet"; a CID means "must still be this one".
			if (body.swapRecord !== undefined && (existing?.cid ?? null) !== body.swapRecord) {
				throw new FakeXrpcError(400, 'InvalidSwap', `Record was at ${existing?.cid ?? 'null'}`)
			}
			const cid = nextCid()
			records.set(body.rkey, { cid, value: body.record, writtenAt: now() })
			if (body.collection === FS) observeSite(did, body.rkey, cid)
			return { uri: `at://${did}/${body.collection}/${body.rkey}`, cid }
		},
		// The token only has to reach the fake spindle a test injects, which reads who and what it was minted for.
		'com.atproto.server.getServiceAuth': (did, params) => ({
			token: `service-auth:${did}:${params.get('aud')}:${params.get('lxm')}`,
		}),
		'com.atproto.repo.deleteRecord': (did, _, body) => {
			if (body.repo !== did) throw new FakeXrpcError(401, 'AuthenticationRequired')
			const existing = collection(did, body.collection).get(body.rkey)
			if (body.swapRecord !== undefined && existing && existing.cid !== body.swapRecord) {
				throw new FakeXrpcError(400, 'InvalidSwap', `Record was at ${existing.cid}`)
			}
			collection(did, body.collection).delete(body.rkey)
			if (body.collection === FS) observeSite(did, body.rkey, null)
			return {}
		},
	}

	// ── wisp, reached through the PDS proxy ──────────────────────────────────

	const wisp: Record<string, Method> = {
		'place.wisp.v2.site.getList': (did) => ({
			sites: [...cacheOf(did)].map(([rkey, row]) => {
				const account = addresses(did)
				const claim = canonicalAddressClaim(account, rkey)
				const host = claim === null ? null : siteAddressHost(claim, rkey, hosts)
				const manifest = collection(did, FS).get(rkey)?.value
				return {
					siteRkey: rkey,
					displayName: typeof manifest?.site === 'string' && manifest.site !== rkey ? manifest.site : undefined,
					createdAt: new Date(row.createdAt).toISOString(),
					updatedAt: new Date(row.updatedAt).toISOString(),
					domains: domainsOfSite(did, rkey),
					recordCid: row.recordCid,
					needsAttention: row.needsAttention || undefined,
					address:
						claim && host
							? { siteRkey: rkey, domain: claim, url: `https://${host}/`, pinned: isAddressPinned(account, rkey) }
							: undefined,
				}
			}),
		}),
		'place.wisp.v2.privateSite.list': (did) => ({
			sites: [...privateSites].flatMap(([siteId, row]) =>
				row.did === did
					? [
							{
								siteId,
								name: row.name,
								fileCount: row.fileCount,
								totalBytes: row.totalBytes,
								createdAt: new Date(row.createdAt).toISOString(),
								expiresAt: row.expiresAt === null ? undefined : new Date(row.expiresAt).toISOString(),
								expired: row.expiresAt !== null && row.expiresAt <= now(),
								shareCount: row.shareCount,
								url: `https://${siteId}.private.${baseHost}/`,
							},
						]
					: [],
			),
		}),
		'place.wisp.v2.domain.getList': (did) => {
			const sitesDefault = defaultAddressClaim(addresses(did))
			return {
				domains: [
					...[...wispDomains].flatMap(([domain, row]) =>
						row.did === did
							? [
									{
										domain,
										kind: 'wisp',
										status: 'verified',
										verified: true,
										siteRkey: row.siteRkey ?? undefined,
										sitesDefault: domain === sitesDefault,
										sitesHost: siteOriginHost(domain, hosts) ?? undefined,
									},
								]
							: [],
					),
					...[...customDomains].flatMap(([domain, row]) => (row.did === did ? [customSummary(domain, row)] : [])),
				].sort((a, b) => a.domain.localeCompare(b.domain)),
			}
		},

		'place.wisp.v2.secret.list': (did) => ({
			secrets: [...entryOf(secrets, did)].map(([name, row]) => ({
				name,
				createdAt: new Date(row.createdAt).toISOString(),
				...(row.lastRotatedAt === null ? {} : { lastRotatedAt: new Date(row.lastRotatedAt).toISOString() }),
			})),
		}),
		'place.wisp.v2.secret.create': (did, _, body) => {
			const name = String(body.name ?? '')
			if (!/^[A-Za-z0-9._-]{1,64}$/.test(name)) throw new FakeXrpcError(400, 'InvalidRequest', 'invalid secret name')
			const owned = entryOf(secrets, did)
			if (owned.has(name)) throw new FakeXrpcError(409, 'AlreadyExists', 'a secret with that name already exists')
			const row: SecretRow = { token: body.token ?? `whsec_${nextCid()}`, createdAt: now(), lastRotatedAt: null }
			owned.set(name, row)
			return { name, token: row.token, createdAt: new Date(row.createdAt).toISOString() }
		},
		'place.wisp.v2.secret.rotate': (did, _, body) => {
			const row = entryOf(secrets, did).get(body.name) ?? notFound('secret not found')
			row.token = body.token ?? `whsec_${nextCid()}`
			row.lastRotatedAt = now()
			return { name: body.name, token: row.token, rotatedAt: new Date(row.lastRotatedAt).toISOString() }
		},
		'place.wisp.v2.secret.delete': (did, _, body) => {
			if (!entryOf(secrets, did).delete(body.name)) notFound('secret not found')
			return {}
		},
		'place.wisp.v2.webhook.listDeliveries': (did, params) => ({
			deliveries: [...(deliveries.get(did) ?? [])]
				.sort((a, b) => b.deliveredAt - a.deliveredAt)
				.slice(0, Number(params.get('limit') ?? 100))
				.map((row) => ({ ...row, deliveredAt: new Date(row.deliveredAt).toISOString() })),
		}),
		'place.wisp.v2.account.getStatus': (did) => {
			const supporter = directory.get(did)?.supporter === true
			const megabytes = (count: number) => count * 1024 * 1024
			return {
				did,
				supporter,
				limits: {
					siteBytes: megabytes(supporter ? 1000 : 300),
					fileBytes: megabytes(100),
					fileCount: 2000,
					privateSiteBytes: megabytes(100),
					privateSiteFileCount: 2000,
					wispSubdomains: subdomainLimit(did) ?? undefined,
				},
			}
		},
		'place.wisp.v2.site.awaitRecord': async (did, params) => {
			const uri = params.get('uri') ?? ''
			const cid = params.get('cid') ?? ''
			const rkey = uri.split('/').pop() ?? ''
			if (uri !== `at://${did}/${FS}/${rkey}`) {
				throw new FakeXrpcError(400, 'InvalidRequest', 'that is not a site of this account')
			}
			const first = rolloutOf(did, rkey, cid)
			if (first.revision !== Number(params.get('after') ?? -1)) return { uri, cid, ...first }
			await new Promise((resolve) => setTimeout(resolve, Math.min((options.rolloutTime ?? 0) / ROLLOUT_STEPS, 5000)))
			return { uri, cid, ...rolloutOf(did, rkey, cid) }
		},
		'place.wisp.v2.site.sync': (did) => ({ found: collection(did, FS).size, queued: 0 }),
		'place.wisp.v2.site.delete': (did, _, body) => {
			if (!cacheOf(did).has(body.siteRkey)) notFound('site not found')
			const unmappedDomains = domainsOfSite(did, body.siteRkey)
			for (const row of [...wispDomains.values(), ...customDomains.values()]) {
				if (row.did === did && row.siteRkey === body.siteRkey) row.siteRkey = null
			}
			pins.get(did)?.delete(body.siteRkey)
			return { siteRkey: body.siteRkey, deleted: true, unmappedDomains }
		},
		'place.wisp.v2.site.setAddress': (did, _, body) => {
			if (body.domain === undefined) pins.get(did)?.delete(body.siteRkey)
			else {
				ownedWisp(did, body.domain)
				entryOf(pins, did).set(body.siteRkey, body.domain)
			}
			const claim = canonicalAddressClaim(addresses(did), body.siteRkey)
			const host = claim === null ? null : siteAddressHost(claim, body.siteRkey, hosts)
			return {
				siteRkey: body.siteRkey,
				...(claim && host
					? {
							address: {
								siteRkey: body.siteRkey,
								domain: claim,
								url: `https://${host}/`,
								pinned: isAddressPinned(addresses(did), body.siteRkey),
							},
						}
					: {}),
			}
		},
		'place.wisp.v2.privateSite.create': (did, _, body: FormData) => {
			const name = String(body.get('name') ?? '').trim()
			const uploaded = body.getAll('files').filter((part): part is File => part instanceof File)
			if (!name || uploaded.length === 0)
				throw new FakeXrpcError(400, 'InvalidRequest', 'a name and files are required')
			const minutes = body.get('expiryMinutes')
			const lifetime = minutes === null ? 7 * 24 * 60 : Number(minutes)
			const siteId = `3m${nextCid().slice(-11)}`
			const row: PrivateSiteRow = {
				did,
				name,
				fileCount: uploaded.length,
				totalBytes: uploaded.reduce((sum, file) => sum + file.size, 0),
				createdAt: now(),
				expiresAt: lifetime === 0 ? null : now() + lifetime * 60_000,
				shareCount: 0,
			}
			privateSites.set(siteId, row)
			return {
				siteId,
				name,
				fileCount: row.fileCount,
				totalBytes: row.totalBytes,
				createdAt: new Date(row.createdAt).toISOString(),
				...(row.expiresAt === null ? {} : { expiresAt: new Date(row.expiresAt).toISOString() }),
				url: `https://${siteId}.private.${baseHost}/`,
			}
		},
		'place.wisp.v2.privateSite.open': (did, _, body) => {
			if (privateSites.get(body.siteId)?.did !== did) notFound('private site not found')
			return { url: `https://${body.siteId}.private.${baseHost}/?owner=${nextCid().slice(-8)}` }
		},
		'place.wisp.v2.privateSite.listShares': (did, params) => {
			const siteId = params.get('siteId') ?? ''
			if (privateSites.get(siteId)?.did !== did) notFound('private site not found')
			const iso = (at: number | null) => (at === null ? undefined : new Date(at).toISOString())
			return {
				shares: [...shares.values()]
					.filter((share) => share.siteId === siteId)
					.sort((a, b) => b.createdAt - a.createdAt)
					.map((share) => ({
						shareId: share.shareId,
						tokenPrefix: share.tokenPrefix,
						label: share.label,
						audienceDid: share.audienceDid,
						createdAt: new Date(share.createdAt).toISOString(),
						expiresAt: iso(share.expiresAt),
						revokedAt: iso(share.revokedAt),
						lastUsedAt: iso(share.lastUsedAt),
						status:
							share.revokedAt !== null
								? 'revoked'
								: share.expiresAt !== null && share.expiresAt <= now()
									? 'expired'
									: 'active',
					})),
			}
		},
		'place.wisp.v2.privateSite.createShare': (did, _, body) => {
			const site = privateSites.get(body.siteId)
			if (site?.did !== did) return notFound('private site not found')
			const token = nextCid().slice(-16)
			const lifetime = body.expiryMinutes ?? 7 * 24 * 60
			const share: ShareRow = {
				siteId: body.siteId,
				shareId: `sh${token.slice(0, 10)}`,
				tokenPrefix: token.slice(0, 6),
				label: body.label,
				audienceDid: body.audienceDid,
				createdAt: now(),
				expiresAt: lifetime === 0 ? null : now() + lifetime * 60_000,
				revokedAt: null,
				lastUsedAt: null,
			}
			shares.set(share.shareId, share)
			site.shareCount += 1
			return {
				shareId: share.shareId,
				siteId: share.siteId,
				url: `https://${baseHost}/p/${token}`,
				createdAt: new Date(share.createdAt).toISOString(),
				...(share.expiresAt === null ? {} : { expiresAt: new Date(share.expiresAt).toISOString() }),
				...(share.audienceDid ? { audienceDid: share.audienceDid } : {}),
			}
		},
		'place.wisp.v2.privateSite.revokeShare': (did, _, body) => {
			const site = privateSites.get(body.siteId)
			const share = shares.get(body.shareId)
			if (site?.did !== did || !share || share.siteId !== body.siteId) return notFound('share link not found')
			if (share.revokedAt === null) {
				share.revokedAt = now()
				site.shareCount -= 1
			}
			return { shareId: share.shareId, revoked: true }
		},
		'place.wisp.v2.privateSite.delete': (did, _, body) => {
			if (privateSites.get(body.siteId)?.did !== did) notFound('private site not found')
			privateSites.delete(body.siteId)
			for (const share of [...shares.values()]) if (share.siteId === body.siteId) shares.delete(share.shareId)
			offers.delete(`site:${body.siteId}`)
			return { siteId: body.siteId, deleted: true }
		},
		'place.wisp.v2.domain.getStatus': (_, params) => {
			const domain = params.get('domain') ?? ''
			const label = domain.endsWith(`.${baseHost}`) ? domain.slice(0, -baseHost.length - 1) : null
			if (label !== null && !/^[a-z0-9]([a-z0-9-]{1,61}[a-z0-9])?$/.test(label)) {
				throw new FakeXrpcError(400, 'InvalidDomain', 'that is not a valid subdomain')
			}
			const claimed = wispDomains.has(domain) || customDomains.has(domain)
			return { domain, status: claimed ? 'alreadyClaimed' : 'unclaimed' }
		},
		'place.wisp.v2.domain.claimSubdomain': (did, _, body) => {
			const domain = `${String(body.handle).toLowerCase()}.${baseHost}`
			if (wispDomains.has(domain)) throw new FakeXrpcError(409, 'AlreadyClaimed', 'that subdomain is taken')
			const limit = subdomainLimit(did)
			if (limit !== null && heldSubdomains(did) >= limit) {
				throw new FakeXrpcError(400, 'DomainLimitReached', `you already hold ${limit} subdomains`)
			}
			wispDomains.set(domain, {
				did,
				siteRkey: body.siteRkey ?? null,
				sitesDefault: heldSubdomains(did) === 0,
				createdAt: now(),
			})
			return { domain, kind: 'wisp', status: 'verified', siteRkey: body.siteRkey }
		},
		'place.wisp.v2.domain.claim': (did, _, body) => {
			const domain = String(body.domain).toLowerCase()
			if (!/^([a-z0-9-]+\.)+[a-z]{2,}$/.test(domain))
				throw new FakeXrpcError(400, 'InvalidDomain', 'that is not a domain name')
			if (customDomains.has(domain)) throw new FakeXrpcError(409, 'AlreadyClaimed', 'that domain is already claimed')
			const row: CustomDomainRow = {
				did,
				id: nextCid().slice(-16),
				siteRkey: body.siteRkey ?? null,
				verified: false,
				createdAt: now(),
				lastCheckedAt: null,
				txt: [],
			}
			customDomains.set(domain, row)
			return customSummary(domain, row)
		},
		'place.wisp.v2.domain.delete': (did, _, body) => {
			if (wispDomains.get(body.domain)?.did === did) wispDomains.delete(body.domain)
			else if (customDomains.get(body.domain)?.did === did) customDomains.delete(body.domain)
			else notFound('domain not found')
			offers.delete(body.domain)
			return { domain: body.domain, deleted: true }
		},
		'place.wisp.v2.domain.setDefault': (did, _, body) => {
			ownedWisp(did, body.domain)
			for (const [domain, row] of wispDomains) if (row.did === did) row.sitesDefault = domain === body.domain
			return { domain: body.domain, sitesHost: siteOriginHost(body.domain, hosts) ?? '' }
		},
		'place.wisp.v2.domain.verify': (did, _, body) => {
			const row = ownedCustom(did, body.domain)
			row.lastCheckedAt = now()
			row.verified = (row.txt ?? [row.did]).includes(did)
			return {
				domain: body.domain,
				kind: 'custom',
				status: row.verified ? 'verified' : 'pendingVerification',
				verified: row.verified,
				error: row.verified ? undefined : `no TXT record at _wisp.${body.domain} names ${did} yet`,
			}
		},
		'place.wisp.v2.domain.addSite': (did, _, body) => {
			if (!cacheOf(did).has(body.siteRkey)) notFound('site not found')
			const row =
				wispDomains.get(body.domain)?.did === did ? ownedWisp(did, body.domain) : ownedCustom(did, body.domain)
			row.siteRkey = body.siteRkey
			return {
				domain: body.domain,
				kind: wispDomains.has(body.domain) ? 'wisp' : 'custom',
				status: 'verified',
				siteRkey: body.siteRkey,
				mapped: true,
			}
		},
		'place.wisp.v2.domain.removeSite': (did, _, body) => {
			const row =
				wispDomains.get(body.domain)?.did === did ? ownedWisp(did, body.domain) : ownedCustom(did, body.domain)
			row.siteRkey = null
			return {
				domain: body.domain,
				kind: wispDomains.has(body.domain) ? 'wisp' : 'custom',
				status: 'verified',
				mapped: false,
			}
		},
		'place.wisp.v2.transfer.offer': (did, _, body) => {
			const { subject, recipient } = body as { subject: OfferRow['subject']; recipient: Did }
			if (recipient === did) throw new FakeXrpcError(400, 'InvalidRequest', 'you already hold it')
			const holds = subject.domain
				? (wispDomains.get(subject.domain) ?? customDomains.get(subject.domain))?.did === did
				: privateSites.get(subject.siteId ?? '')?.did === did
			if (!holds) notFound('you do not hold that')
			const offer: OfferRow = { subject, sender: did, recipient, createdAt: now() }
			offers.set(subjectKey(subject), offer)
			return offerView(offer)
		},
		'place.wisp.v2.transfer.cancel': (did, _, body) => {
			const offer = offers.get(subjectKey(body.subject))
			if (!offer || (offer.sender !== did && offer.recipient !== did)) notFound('no such offer')
			offers.delete(subjectKey(body.subject))
			return { subject: body.subject, cancelled: true }
		},
		'place.wisp.v2.transfer.list': (did) => ({
			incoming: [...offers.values()].filter((offer) => offer.recipient === did).map(offerView),
			outgoing: [...offers.values()].filter((offer) => offer.sender === did).map(offerView),
		}),
		'place.wisp.v2.transfer.accept': (did, _, body) => {
			const { subject, siteRkey } = body as { subject: OfferRow['subject']; siteRkey?: string }
			const offer = offers.get(subjectKey(subject))
			if (!offer || offer.recipient !== did) return notFound('no offer to you for that')
			if (siteRkey && !cacheOf(did).has(siteRkey)) {
				throw new FakeXrpcError(503, 'SiteNotReady', 'the site is still being processed; try again in a moment')
			}
			if (subject.siteId) {
				const site = privateSites.get(subject.siteId) ?? notFound('private site not found')
				site.did = did
			} else if (subject.domain && wispDomains.has(subject.domain)) {
				const limit = subdomainLimit(did)
				if (limit !== null && heldSubdomains(did) >= limit) {
					throw new FakeXrpcError(400, 'DomainLimitReached', `the account already holds ${limit} subdomains`)
				}
				const row = wispDomains.get(subject.domain) as WispDomainRow
				const wasDefault = row.sitesDefault
				for (const [rkey, pinned] of pins.get(offer.sender) ?? [])
					if (pinned === subject.domain) pins.get(offer.sender)?.delete(rkey)
				// It arrives as the recipient's newest claim, so none of the recipient's sites change address.
				Object.assign(row, {
					did,
					siteRkey: siteRkey ?? null,
					sitesDefault: heldSubdomains(did) === 0,
					createdAt: now(),
				})
				if (wasDefault) {
					const oldest = [...wispDomains.values()]
						.filter((other) => other.did === offer.sender)
						.sort((a, b) => a.createdAt - b.createdAt)[0]
					if (oldest) oldest.sitesDefault = true
				}
			} else if (subject.domain) {
				const row = customDomains.get(subject.domain) ?? notFound('domain not found')
				if (!(row.txt ?? [row.did]).includes(did)) {
					throw new FakeXrpcError(
						400,
						'OwnershipNotProven',
						`add a TXT record at _wisp.${subject.domain} with the value ${did}, then try again`,
					)
				}
				Object.assign(row, { did, siteRkey: siteRkey ?? null, lastCheckedAt: now() })
			}
			offers.delete(subjectKey(subject))
			return { subject, sender: offer.sender, siteRkey }
		},
	}

	const offerView = (offer: OfferRow) => ({
		subject: offer.subject,
		sender: offer.sender,
		recipient: offer.recipient,
		createdAt: new Date(offer.createdAt).toISOString(),
		expiresAt: new Date(offer.createdAt + OFFER_LIFETIME_MS).toISOString(),
	})

	// ── The wire ─────────────────────────────────────────────────────────────

	const delay = () => {
		const { latency = 0 } = options
		const ms = typeof latency === 'number' ? latency : latency[0] + Math.random() * (latency[1] - latency[0])
		return new Promise<void>((resolve) => setTimeout(resolve, ms))
	}

	const json = (status: number, body: unknown) =>
		new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } })

	const handlerFor =
		(did: Did): FetchHandler =>
		async (pathname, init) => {
			await delay()
			if (dead.has(did)) {
				expire(did)
				throw new SessionExpiredError(did)
			}
			const url = new URL(pathname, 'https://pds.invalid')
			const nsid = url.pathname.replace(/^\/xrpc\//, '')
			const proxied = new Headers(init.headers).has('atproto-proxy')
			const method = (proxied ? wisp : pds)[nsid]
			if (!method)
				return json(proxied ? 404 : 501, { error: 'MethodNotImplemented', message: `the fake network has no ${nsid}` })
			try {
				const body = typeof init.body === 'string' ? JSON.parse(init.body) : init.body
				const answer = await method(did, url.searchParams, body)
				return answer instanceof Response ? answer : json(200, answer ?? {})
			} catch (error) {
				if (error instanceof FakeXrpcError) return json(error.status, { error: error.error, message: error.message })
				throw error
			}
		}

	// ── Who is signed in ─────────────────────────────────────────────────────

	const toAccount = (seed: FakeAccountSeed): Account => ({
		did: seed.did,
		handle: seed.handle,
		displayName: seed.displayName,
		avatar: seed.avatar,
		pds: seed.pds ?? 'https://pds.invalid',
		status: dead.has(seed.did) ? 'expired' : 'ready',
	})

	const accounts = createStore<readonly Account[]>(seeds.filter((seed) => seed.signedIn).map(toAccount))
	const expire = (did: Did) =>
		accounts.update((list) =>
			list.map((account) => (account.did === did ? { ...account, status: 'expired' } : account)),
		)

	const sessions: Sessions = {
		accounts,
		ready: createStore(true),
		handlerFor,
		signIn: async (identifier, options = {}) => {
			await delay()
			const wanted = identifier.replace(/^@/, '').toLowerCase()
			const seed = seeds.find((candidate) => candidate.handle === wanted || candidate.did === wanted)
			if (!seed) throw new Error('could not find that account')
			dead.delete(seed.did)
			if (options.addOn) entryOfSet(granted, seed.did).add(options.addOn)
			// An account already listed keeps its place.
			accounts.update((list) =>
				list.some((account) => account.did === seed.did)
					? list.map((account) => (account.did === seed.did ? toAccount(seed) : account))
					: [...list, toAccount(seed)],
			)
		},
		addOns: async (did) => [...(granted.get(did) ?? [])],
		completeSignIn: async () => {
			throw new Error('the fake network signs in without leaving the page')
		},
		signOut: async (did) => {
			await delay()
			accounts.update((list) => list.filter((account) => account.did !== did))
		},
		resolveHandle: async (handle) => {
			await delay()
			return seeds.find((seed) => seed.handle === handle.toLowerCase())?.did ?? null
		},
	}

	return {
		sessions,
		handlerFor,
		sitesHost,
		/** Direct access for seeding and for assertions. */
		state: {
			repos,
			blobs,
			siteCache,
			wispDomains,
			customDomains,
			pins,
			privateSites,
			shares,
			offers,
			directory,
			secrets,
			deliveries,
			nameservers,
		},
		nameservers: async (apex: string) => {
			await delay()
			return nameservers.get(apex) ?? []
		},
		/**
		 * Writes a site as a deploy would have, backdated so lists have a history: `files` small blobs in
		 * the account's PDS and a manifest naming them, so copies and deletes have something real to move.
		 */
		async seedSite(
			did: Did,
			rkey: string,
			at: number,
			extra: { needsAttention?: boolean; site?: string; files?: number; updatedAt?: number } = {},
		) {
			const entries = await Promise.all(
				Array.from({ length: extra.files ?? 3 }, async (_, index) => {
					const name = index === 0 ? 'index.html' : `asset-${index}.js`
					const blob = await storeBlob(
						did,
						new TextEncoder().encode(`${did}/${rkey}/${name}`),
						'application/octet-stream',
					)
					const mimeType = index === 0 ? 'text/html' : 'text/javascript'
					return { name, node: { $type: `${FS}#file`, type: 'file', blob, encoding: 'gzip', mimeType, base64: false } }
				}),
			)
			const cid = nextCid()
			collection(did, FS).set(rkey, {
				cid,
				value: {
					$type: FS,
					site: extra.site ?? rkey,
					root: { $type: `${FS}#directory`, type: 'directory', entries },
					fileCount: entries.length,
					createdAt: new Date(at).toISOString(),
				},
			})
			cacheOf(did).set(rkey, {
				createdAt: at,
				updatedAt: extra.updatedAt ?? at,
				recordCid: cid,
				needsAttention: extra.needsAttention ?? false,
			})
		},
		/** Puts a record straight into an account's repo, as another app writing to it would. */
		seedRecord(did: Did, name: string, rkey: string, value: Record<string, unknown>) {
			collection(did, name).set(rkey, { cid: nextCid(), value })
		},
		/** Makes a signed-in account's session die, as a revocation elsewhere would. */
		revoke(did: Did) {
			dead.add(did)
		},
		collectionNames: { FS, SUBFS },
	}
}

export type FakeNetwork = ReturnType<typeof createFakeNetwork>
