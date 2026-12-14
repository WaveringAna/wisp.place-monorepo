/**
 * The DID this deployment answers to as an XRPC service, and the service
 * entries its DID document publishes. The did.json route and the service-JWT
 * verifier both read it, so a token is accepted for exactly the services the
 * document advertises.
 */

/** atproto services are addressed by did:plc or did:web. */
export type ServiceDid = `did:${'plc' | 'web'}:${string}`
export type ServiceId = `#${string}`

export interface ServiceIdentity {
	did: ServiceDid
	/** Fragments of the `service` entries in the DID document, each starting with `#`. */
	serviceIds: ServiceId[]
}

const DEFAULT_SERVICE_IDS: ServiceId[] = ['#wisp_xrpc']
const DID_RE = /^did:(?:plc|web):[a-zA-Z0-9._:%-]+$/

const isServiceDid = (value: string): value is ServiceDid => DID_RE.test(value)
const isServiceId = (value: string): value is ServiceId => value.startsWith('#')

/** LOCAL_DEV, not NODE_ENV: bun inlines NODE_ENV into the production binary at build time. */
export const resolveServiceIdentity = (env: Record<string, string | undefined>): ServiceIdentity => {
	const did = env.SERVICE_DID ?? (env.LOCAL_DEV === 'true' ? 'did:web:localhost' : 'did:web:wisp.place')
	if (!isServiceDid(did)) {
		throw new Error(`SERVICE_DID must be a DID such as did:web:wisp.place, got ${JSON.stringify(did)}`)
	}

	const parsed = (env.SERVICE_IDS ?? '')
		.split(',')
		.map((id) => id.trim())
		.filter(isServiceId)

	return { did, serviceIds: parsed.length > 0 ? Array.from(new Set(parsed)) : DEFAULT_SERVICE_IDS }
}

/**
 * The `aud` values a service JWT may carry to reach this deployment: the bare
 * DID (older issuers) and the DID with one of its own service fragments.
 */
export const serviceAudiences = ({
	did,
	serviceIds,
}: ServiceIdentity): Array<ServiceDid | `${ServiceDid}${ServiceId}`> => [
	did,
	...serviceIds.map((id) => `${did}${id}` as const),
]
