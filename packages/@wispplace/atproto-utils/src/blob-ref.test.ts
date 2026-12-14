import { describe, expect, test } from 'bun:test'
import { BlobRef } from '@atproto/api'
import { CID } from 'multiformats/cid'
import { computeCID } from './blob'
import { computeCIDFromDigest, extractBlobCid, extractBlobMap, extractBlobMimeType, extractBlobSize } from './blob-ref'

const CID_STRING = 'bafkreie56uer6qjm7mqckb52xtd3mecy77t5axnumzdcnhjzpcwiin6zue'
const json = { $type: 'blob', ref: { $link: CID_STRING }, mimeType: 'text/plain', size: 3 }
const instance = new BlobRef(CID.parse(CID_STRING), 'text/plain', 3)

const file = (blob: unknown) => ({ $type: 'place.wisp.fs#file', type: 'file' as const, blob })

describe('blob refs in both representations', () => {
	test('extractBlobCid, mime type and size read BlobRef instances, plain JSON and the legacy form', () => {
		for (const blob of [json, instance]) {
			expect(extractBlobCid(blob)).toBe(CID_STRING)
			expect(extractBlobMimeType(blob)).toBe('text/plain')
			expect(extractBlobSize(blob)).toBe(3)
		}
		expect(extractBlobCid({ cid: CID_STRING, mimeType: 'text/plain' })).toBe(CID_STRING)
		expect(extractBlobCid({ $link: CID_STRING })).toBe(CID_STRING)
		expect(extractBlobCid({ ref: 'nope' })).toBeNull()
		expect(extractBlobCid(null)).toBeNull()
	})

	test('extractBlobMap keys files by path for either representation and keeps the ref as given', () => {
		for (const blob of [json, instance]) {
			const map = extractBlobMap({
				entries: [
					{ name: 'a.txt', node: file(blob) },
					{ name: 'dir', node: { type: 'directory', entries: [{ name: 'b.txt', node: file(blob) }] } },
					{ name: 'sub', node: { type: 'subfs', subject: 'at://did:plc:x/place.wisp.subfs/y' } },
					{ name: 'future', node: { $type: 'place.wisp.fs#somethingNew' } },
				],
			})
			expect([...map.keys()]).toEqual(['a.txt', 'dir/b.txt'])
			expect(map.get('dir/b.txt')).toEqual({ blobRef: blob, cid: CID_STRING })
			expect(map.get('a.txt')!.blobRef).toBe(blob)
		}
	})

	test('computeCIDFromDigest matches computeCID', () => {
		const bytes = new TextEncoder().encode('hello')
		const digest = new Uint8Array(new Bun.CryptoHasher('sha256').update(bytes).digest())
		expect(computeCIDFromDigest(digest)).toBe(computeCID(bytes))
		expect(() => computeCIDFromDigest(new Uint8Array(31))).toThrow()
	})
})
