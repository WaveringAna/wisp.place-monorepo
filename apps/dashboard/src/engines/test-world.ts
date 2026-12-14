import type { FetchHandler } from '@atcute/client'
import type { Did } from '@atcute/lexicons'
import { type AccountClients, clientsFor } from '../api/clients'
import { type PrivateSite, type PublicSite, privateSiteKey, toPublicSite } from '../model/sites'
import { createFakeNetwork, type FakeNetworkOptions } from '../testing/fake-network'
import type { MovePlan } from './move-site'

export const ANA: Did = 'did:plc:ana'
export const NEKO: Did = 'did:plc:neko'
const SERVICE = 'did:web:wisp.place'
const FS = 'place.wisp.fs'

/** Wraps an account's requests, so a test can make one kind of request fail. */
export type Tamper = (pathname: string, pass: () => Promise<Response>) => Promise<Response>

/** Two accounts on an in-memory network, answering at once unless a test asks otherwise. */
export function createWorld(
	options: FakeNetworkOptions & { tamper?: Partial<Record<Did, Tamper>>; supporters?: Did[] } = {},
) {
	const network = createFakeNetwork(
		[
			{ did: ANA, handle: 'ana.test', signedIn: true, supporter: options.supporters?.includes(ANA) },
			{ did: NEKO, handle: 'neko.test', signedIn: true, supporter: options.supporters?.includes(NEKO) },
		],
		{ latency: 0, ...options },
	)
	const clients = (did: Did): AccountClients => {
		const real = network.handlerFor(did)
		const tamper = options.tamper?.[did]
		const handler: FetchHandler = tamper ? (pathname, init) => tamper(pathname, () => real(pathname, init)) : real
		return clientsFor(did, handler, SERVICE)
	}
	const { state } = network
	const manifest = (did: Did, rkey: string) => state.repos.get(did)?.get(FS)?.get(rkey)
	return {
		network,
		state,
		ana: clients(ANA),
		neko: clients(NEKO),
		manifest,
		/** The CIDs of the files a site's manifest names, in order. */
		fileCids: (did: Did, rkey: string): string[] => {
			const root = (
				manifest(did, rkey)?.value as { root?: { entries?: { node: { blob?: { ref?: { $link?: string } } } }[] } }
			)?.root
			return (root?.entries ?? []).flatMap((entry) => entry.node.blob?.ref?.$link ?? [])
		},
		listed: (did: Did, rkey: string) => state.siteCache.get(did)?.has(rkey) ?? false,
	}
}

export type World = ReturnType<typeof createWorld>

export const publicSite = (did: Did, rkey: string): PublicSite => toPublicSite(did, { siteRkey: rkey, domains: [] })

export const privateSite = (did: Did, siteId: string, name: string): PrivateSite => ({
	kind: 'private',
	key: privateSiteKey(did, siteId),
	did,
	siteId,
	name,
	createdAt: 0,
	expiresAt: null,
	expired: false,
	shareCount: 0,
	address: '',
	fileCount: 1,
	totalBytes: 1,
})

/** A move of `site` from ana to neko, as the dialog would plan it. */
export const planFor = (world: World, site: MovePlan['site'], overrides: Partial<MovePlan> = {}): MovePlan => ({
	site,
	from: world.ana,
	to: world.neko,
	fromHandle: 'ana.test',
	toHandle: 'neko.test',
	targetName: site.kind === 'public' ? site.rkey : site.name,
	replace: false,
	domains: [],
	...overrides,
})
