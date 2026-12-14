import { describe, expect, test } from 'bun:test'
import { base64Bytes, base64FallbackEligible, blobUploadMimeType, MAX_GZIP_INPUT_BYTES, shouldGzip } from './encoding'
import { nextTid } from './util'

describe('encoding policy', () => {
	test('gzips text-like files up to 16 MiB, never _redirects', () => {
		expect(shouldGzip({ path: 'a.html', mimeType: 'text/html', size: MAX_GZIP_INPUT_BYTES })).toBe(true)
		expect(shouldGzip({ path: 'a.html', mimeType: 'text/html', size: MAX_GZIP_INPUT_BYTES + 1 })).toBe(false)
		expect(shouldGzip({ path: '_redirects', mimeType: 'text/plain', size: 1 })).toBe(false)
		expect(shouldGzip({ path: 'docs/_redirects', mimeType: 'text/plain', size: 1 })).toBe(false)
		expect(shouldGzip({ path: 'a.png', mimeType: 'image/png', size: 1 })).toBe(false)
		expect(shouldGzip({ path: 'a.wav', mimeType: 'audio/wav', size: 1 })).toBe(true)
	})

	test('base64 fallback covers compressed text only', () => {
		expect(base64FallbackEligible({ path: 'a.css', mimeType: 'text/css', size: 1 })).toBe(true)
		expect(base64FallbackEligible({ path: 'a.json', mimeType: 'application/json', size: 1 })).toBe(true)
		expect(base64FallbackEligible({ path: 'a.svg', mimeType: 'image/svg+xml', size: 1 })).toBe(false)
		expect(base64FallbackEligible({ path: 'a.html', mimeType: 'text/html', size: MAX_GZIP_INPUT_BYTES + 1 })).toBe(
			false,
		)
	})

	test('uploads compressed bytes and any HTML as application/octet-stream', () => {
		expect(blobUploadMimeType('text/css', true)).toBe('application/octet-stream')
		expect(blobUploadMimeType('text/html; charset=utf-8', false)).toBe('application/octet-stream')
		expect(blobUploadMimeType('image/png', false)).toBe('image/png')
	})

	test('base64Bytes matches Buffer for every padding length', () => {
		for (let length = 0; length < 70; length++) {
			const bytes = crypto.getRandomValues(new Uint8Array(length))
			expect(new TextDecoder().decode(base64Bytes(bytes))).toBe(Buffer.from(bytes).toString('base64'))
		}
	})
})

describe('nextTid', () => {
	test('is a valid, strictly increasing AT Protocol TID', () => {
		const tids = Array.from({ length: 1000 }, nextTid)
		for (const tid of tids) expect(tid).toMatch(/^[234567abcdefghij][234567abcdefghijklmnopqrstuvwxyz]{12}$/)
		expect([...tids].sort()).toEqual(tids)
		expect(new Set(tids).size).toBe(tids.length)
	})
})
