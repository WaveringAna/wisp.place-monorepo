import { describe, expect, test } from 'bun:test'
import { createHash } from 'node:crypto'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { gunzipSync } from 'node:zlib'
import { compressFile } from '../../../../packages/@wispplace/atproto-utils/src/compression'
import { type GzipExports, gzipWith, instantiateGzip } from './wasm-gzip'
import modulePath from './wispplace-gzip.wasm' with { type: 'file' }

// The corpus every client is held to: cli-rs/crates/wispplace-gzip/tests/fixtures/generate.ts.
const fixtures = join(import.meta.dir, '../../../../cli-rs/crates/wispplace-gzip/tests/fixtures')
const pinned = JSON.parse(readFileSync(join(fixtures, 'corpus.json'), 'utf8')) as {
	file: string
	size: number
	gzipSize: number
	gzipSha256: string
}[]

const moduleBytes = await Bun.file(modulePath).arrayBuffer()
const gzip = await instantiateGzip(moduleBytes)
const sha256 = (bytes: Uint8Array) => createHash('sha256').update(bytes).digest('hex')

/** zlib stamps the platform it was built for into the header; clients write Unix, as the server does in production. */
const asUnix = (gzipped: Uint8Array) => {
	const copy = Uint8Array.from(gzipped)
	copy[9] = 3
	return copy
}

describe('the dashboard gzip', () => {
	test('gzips every corpus file to the bytes pinned for all clients', () => {
		expect(pinned.map((entry) => entry.file)).toEqual(readdirSync(join(fixtures, 'corpus')).sort())
		for (const entry of pinned) {
			const gzipped = gzip(readFileSync(join(fixtures, 'corpus', entry.file)))
			expect([entry.file, gzipped.length, sha256(gzipped)]).toEqual([entry.file, entry.gzipSize, entry.gzipSha256])
		}
	})

	test('matches what the server uploads, byte for byte', () => {
		for (const { file } of pinned) {
			const bytes = readFileSync(join(fixtures, 'corpus', file))
			expect(Buffer.from(gzip(bytes)).equals(Buffer.from(asUnix(compressFile(bytes))))).toBe(true)
		}
	})

	test('writes a header with no name, no time and the Unix OS byte', () => {
		const header = [...gzip(new TextEncoder().encode('hello, wisp!\n')).subarray(0, 10)]
		expect(header).toEqual([0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 3])
	})

	test('compresses an input larger than the memory the module starts with', () => {
		const bytes = new Uint8Array(24 * 1024 * 1024)
		for (let index = 0; index < bytes.length; index++) bytes[index] = (index * 31 + (index >> 9)) & 0xff
		const gzipped = gzip(bytes)
		expect(Buffer.from(gunzipSync(gzipped)).equals(Buffer.from(bytes))).toBe(true)
	})

	test('gives back the memory of one file before the next', async () => {
		const instance = await WebAssembly.instantiate(await WebAssembly.compile(moduleBytes))
		const exports = instance.exports as unknown as GzipExports
		const compress = gzipWith(exports)
		const bytes = readFileSync(join(fixtures, 'corpus', 'bundle.js'))
		compress(bytes)
		const settled = exports.memory.buffer.byteLength
		for (let round = 0; round < 60; round++) compress(bytes)
		expect(exports.memory.buffer.byteLength).toBe(settled)
	})
})
