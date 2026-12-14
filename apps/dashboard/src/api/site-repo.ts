import { ok } from '@atcute/client'
import type { JsonBlobRef, SiteBlobSource, SiteRepo } from '@wispplace/site-records'
import type { AccountClients } from './clients'

/**
 * The account's repository as the site-records library writes to it: records and blobs go straight
 * from this browser to the account's own PDS. Failures are passed on as the client threw them; the
 * library reads their `status` and `error`.
 */
export const siteRepoFor = ({ did, pds }: AccountClients): SiteRepo<JsonBlobRef> & SiteBlobSource => ({
	did,
	getRecord: async (collection, rkey, options) => {
		const { cid, value } = await ok(
			pds.get('com.atproto.repo.getRecord', { params: { repo: did, collection, rkey }, signal: options?.signal }),
		)
		return { cid: cid ?? '', value }
	},
	putRecord: async (collection, rkey, record, options) => {
		const swap = options?.swapRecord === undefined ? {} : { swapRecord: options.swapRecord }
		return ok(
			pds.post('com.atproto.repo.putRecord', {
				input: { repo: did, collection, rkey, record: record as Record<string, unknown>, ...swap },
				signal: options?.signal,
			}),
		)
	},
	deleteRecord: async (collection, rkey, options) => {
		const swap = options?.swapRecord === undefined ? {} : { swapRecord: options.swapRecord }
		await ok(
			pds.post('com.atproto.repo.deleteRecord', {
				input: { repo: did, collection, rkey, ...swap },
				signal: options?.signal,
			}),
		)
	},
	uploadBlob: async (bytes, mimeType, options) => {
		// A Blob, not a stream: browsers cannot send a streamed body over HTTP/1.1, which is what a small PDS speaks.
		const { blob } = await ok(
			pds.post('com.atproto.repo.uploadBlob', {
				input: new Blob([bytes as Uint8Array<ArrayBuffer>], { type: mimeType }),
				headers: { 'content-type': mimeType },
				signal: options?.signal,
			}),
		)
		return { blob: blob as JsonBlobRef, cid: (blob as JsonBlobRef).ref.$link }
	},
	getBlob: (cid, options) =>
		ok(pds.get('com.atproto.sync.getBlob', { params: { did, cid }, as: 'bytes', signal: options?.signal })),
})
