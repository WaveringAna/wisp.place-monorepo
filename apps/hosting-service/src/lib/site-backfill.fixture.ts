/**
 * A loopback PLC directory and PDS for the backfill tests. The lookup reaches
 * them through its real getPdsForDid and safe-fetch path; only the development
 * gate that admits loopback hosts, and the PLC directory URL, are set here.
 */

export const OWNER_DID = 'did:plc:zimrxnxvvkwixvtkazpx3zfx'
/** A DID the fake PLC directory has never seen. */
export const UNKNOWN_DID = 'did:plc:aaaaaaaaaaaaaaaaaaaaaaaa'
export const SITE_RKEY = 'pr-869a409'

export function siteRecord(site = SITE_RKEY) {
	return {
		$type: 'place.wisp.fs',
		site,
		createdAt: '2026-12-10T00:18:24.340Z',
		root: {
			$type: 'place.wisp.fs#directory',
			type: 'directory',
			entries: [
				{
					name: 'index.html',
					node: {
						$type: 'place.wisp.fs#file',
						type: 'file',
						blob: {
							$type: 'blob',
							ref: { $link: 'bafkreid773q7pv2dz4y5ju32gmpvizqcae3prca27cb2vvzzf2wmqdwwpm' },
							mimeType: 'text/html',
							size: 6028,
						},
					},
				},
			],
		},
	}
}

export function recordNotFound(): Response {
	return Response.json({ error: 'RecordNotFound', message: 'Could not locate record' }, { status: 400 })
}

export interface FakePds {
	/** How the PDS answers getRecord for `place.wisp.fs/{rkey}` of OWNER_DID. */
	respond: (rkey: string) => Response | Promise<Response>
	/** Every getRecord rkey asked for, in order. */
	readonly asked: string[]
	stop(): Promise<void>
}

/** Start the fake PLC + PDS and open the loopback gate; stop() closes both again. */
export function startFakePds(): FakePds {
	const asked: string[] = []
	const pds: FakePds = {
		respond: () => recordNotFound(),
		asked,
		async stop() {
			for (const [name, value] of previous) {
				if (value === undefined) delete process.env[name]
				else process.env[name] = value
			}
			await server.stop(true)
		},
	}
	const server = Bun.serve({
		hostname: '127.0.0.1',
		port: 0,
		fetch: (request) => {
			const url = new URL(request.url)
			const path = decodeURIComponent(url.pathname)
			if (path === `/plc/${OWNER_DID}`) {
				return Response.json({
					id: OWNER_DID,
					alsoKnownAs: ['at://release.software'],
					verificationMethod: [],
					service: [{ id: '#atproto_pds', type: 'AtprotoPersonalDataServer', serviceEndpoint: url.origin }],
				})
			}
			if (path.startsWith('/plc/')) return Response.json({ message: 'DID not registered' }, { status: 404 })
			if (path === '/xrpc/com.atproto.repo.getRecord') {
				const rkey = url.searchParams.get('rkey') ?? ''
				asked.push(rkey)
				return pds.respond(rkey)
			}
			return new Response('not found', { status: 404 })
		},
	})
	const settings = {
		// safe-fetch and PDS endpoint validation admit loopback only behind this development gate.
		NODE_ENV: 'development',
		WISP_ALLOW_LOCALHOST_FETCH: '1',
		WISP_PLC_DIRECTORY_URL: `${server.url.origin}/plc`,
	}
	const previous = Object.keys(settings).map((name) => [name, process.env[name]] as const)
	Object.assign(process.env, settings)
	return pds
}
