import { describe, expect, test } from 'bun:test'
import { createHash } from 'node:crypto'
import { readdirSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { compressFile } from './compression'

// The corpus every client is held to: cli-rs/crates/wispplace-gzip/tests/fixtures/generate.ts.
const fixtures = join(import.meta.dir, '../../../../cli-rs/crates/wispplace-gzip/tests/fixtures')
const pinned = JSON.parse(readFileSync(join(fixtures, 'corpus.json'), 'utf8')) as {
	file: string
	gzipSize: number
	gzipSha256: string
}[]

describe('compressFile', () => {
	// A deploy reuses a blob only when its compressed bytes match, so a zlib that compresses
	// differently (another runtime, another zlib build) would upload every site again in full.
	test('gzips every corpus file to the bytes pinned for all clients', () => {
		expect(pinned.map((entry) => entry.file)).toEqual(readdirSync(join(fixtures, 'corpus')).sort())
		for (const entry of pinned) {
			const gzipped = compressFile(readFileSync(join(fixtures, 'corpus', entry.file)))
			// zlib stamps the platform it was built for; production is Linux, which is the Unix byte the corpus has.
			gzipped[9] = 3
			const hash = createHash('sha256').update(gzipped).digest('hex')
			expect([entry.file, gzipped.length, hash]).toEqual([entry.file, entry.gzipSize, entry.gzipSha256])
		}
	})
})
