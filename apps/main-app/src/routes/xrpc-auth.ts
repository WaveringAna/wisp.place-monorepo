import { CompositeDidDocumentResolver, PlcDidDocumentResolver, WebDidDocumentResolver } from '@atcute/identity-resolver'
import { AuthRequiredError } from '@atcute/xrpc-server'
import { ServiceJwtVerifier, type VerifyJwtOptions } from '@atcute/xrpc-server/auth'
import { createPinnedIdentityFetcher, type PinnedIdentityFetcherOptions } from '@wispplace/atproto-utils'
import { type ServiceIdentity, serviceAudiences } from '../lib/service-did'

export type Lxm = Extract<VerifyJwtOptions['lxm'], string>

/** Who signed the service JWT a request carried. */
export interface XrpcCaller {
	did: `did:${string}:${string}`
}

export type XrpcServiceJwtVerifier = Pick<ServiceJwtVerifier, 'verifyRequest'>

/**
 * Verifies service JWTs addressed to this deployment: to its bare DID or to one
 * of the service entries its DID document publishes, never another fragment.
 */
export const createXrpcServiceJwtVerifier = (
	service: ServiceIdentity,
	options: Pick<PinnedIdentityFetcherOptions, 'resolver' | 'transport'> = {},
): ServiceJwtVerifier => {
	// Issuer resolution happens before signature verification. Never use raw fetch here.
	const get = createPinnedIdentityFetcher({
		resolver: options.resolver,
		transport: options.transport,
		timeoutMs: 5_000,
		maxResponseBytes: 20 * 1024,
		maxRedirects: 0,
		// The shared transport also requires both explicit development environment flags.
		allowLoopback: true,
	})
	// The resolver only calls it; the cast drops Bun's extra `fetch.preconnect`, which it never uses.
	const fetchDid = ((input, init) => {
		const url = input instanceof Request ? input.url : input.toString()
		return get(url, { signal: init?.signal ?? (input instanceof Request ? input.signal : undefined) })
	}) as typeof fetch

	return new ServiceJwtVerifier({
		acceptAudiences: serviceAudiences(service),
		resolver: new CompositeDidDocumentResolver({
			methods: {
				// Devnet DIDs exist only in its local PLC directory.
				plc: new PlcDidDocumentResolver(
					Bun.env.WISP_PLC_DIRECTORY_URL ? { apiUrl: Bun.env.WISP_PLC_DIRECTORY_URL } : undefined,
				),
				web: new WebDidDocumentResolver({ fetch: fetchDid }),
			},
		}),
	})
}

const refuse = (message: string): never => {
	throw new AuthRequiredError({ message, wwwAuthenticate: { scheme: 'Bearer' } })
}

/**
 * The caller of an XRPC method, or undefined for an anonymous request. A request
 * that presents credentials which do not verify is refused with
 * AuthRequiredError rather than treated as anonymous.
 */
export const resolveXrpcCaller = async (
	verifier: XrpcServiceJwtVerifier,
	request: Request,
	lxm: Lxm,
): Promise<XrpcCaller | undefined> => {
	const authorization = request.headers.get('authorization')
	if (!authorization) return undefined

	if (!authorization.startsWith('Bearer ')) refuse('missing or invalid authorization header')
	if (!authorization.slice('Bearer '.length).trim()) refuse('missing service authorization token')

	const { issuer } = await verifier.verifyRequest(request, { lxm })
	return { did: issuer }
}
