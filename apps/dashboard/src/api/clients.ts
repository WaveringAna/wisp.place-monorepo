import type {} from '@atcute/atproto'
import { Client, ClientResponseError, type FetchHandler, isXRPCErrorPayload, ok } from '@atcute/client'
import type { Did } from '@atcute/lexicons'
import type { AtprotoDid } from '@atcute/lexicons/syntax'
import type {} from '@wispplace/lexicons/atcute'

/** The service id wisp publishes in its DID document for XRPC. */
const WISP_SERVICE_ID = '#wisp_xrpc'

/** An account's two connections: its own server, and wisp through that server. */
export interface AccountClients {
	did: Did
	/** The account's PDS: records and blobs. */
	pds: Client
	/** wisp's `place.wisp.v2.*` methods. The PDS forwards them and vouches for who is calling. */
	wisp: Client
}

export const clientsFor = (did: Did, handler: FetchHandler, serviceDid: AtprotoDid): AccountClients => ({
	did,
	pds: new Client({ handler }),
	wisp: new Client({ handler, proxy: `${serviceDid}${WISP_SERVICE_ID}` }),
})

export { ok }

/**
 * Calls a procedure whose input is a form with files, which the typed client cannot send. It goes
 * through the same connection (and proxy) and fails the same way a typed call does.
 */
export async function postForm<Output>(
	client: Client,
	nsid: string,
	form: FormData,
	signal?: AbortSignal,
): Promise<Output> {
	const response = await client.handler(`/xrpc/${nsid}`, {
		method: 'POST',
		body: form,
		signal,
		headers: client.proxy ? { 'atproto-proxy': client.proxy } : undefined,
	})
	const data: unknown = await response.json().catch(() => null)
	if (response.ok) return data as Output
	throw new ClientResponseError({
		status: response.status,
		headers: response.headers,
		data: isXRPCErrorPayload(data)
			? data
			: { error: 'UnknownXRPCError', message: `Request failed with status code ${response.status}` },
	})
}
