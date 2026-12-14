import type { SiteCodec } from '@wispplace/site-records'
import type { AsyncGzip } from '../gzip/worker-client'

/**
 * Gzip and SHA-256 for the site-records library, as a browser has them. The gzip is wisp's own
 * (see gzip/wasm-gzip.ts): what it produces decides whether an unchanged file is uploaded again.
 */
export const siteCodec = (gzip: AsyncGzip): SiteCodec => ({
	gzip,
	sha256: async (bytes) => new Uint8Array(await crypto.subtle.digest('SHA-256', bytes as Uint8Array<ArrayBuffer>)),
})
