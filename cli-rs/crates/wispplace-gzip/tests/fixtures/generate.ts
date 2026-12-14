// Writes corpus.json: what every file in corpus/ must gzip to, whichever client compresses it.
// Run from the repository root: bun cli-rs/crates/wispplace-gzip/tests/fixtures/generate.ts
//
// The hashes come from the function the server uploads with. The Rust crate, its WebAssembly
// build and the server are each tested against this file, so regenerate it only when the bytes
// are meant to change: every site would then be uploaded whole once more.
//
// corpus/ holds frozen copies of real site files (a page, a stylesheet, text, an SVG, markdown,
// JSON, the first 160 KB of a minified bundle) and three edge cases. They are test data: edit
// their sources, never these.
import { createHash } from 'node:crypto'
import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { compressFile } from '../../../../../packages/@wispplace/atproto-utils/src/compression'

/** The gzip header's OS byte. zlib writes the platform it was built for; clients write 3 (Unix), as the server does in production. */
const OS_OFFSET = 9
const OS_UNIX = 3

const root = dirname(import.meta.path)
const corpus = join(root, 'corpus')

const entries = readdirSync(corpus)
	.sort()
	.map((file) => {
		const bytes = readFileSync(join(corpus, file))
		const gzipped = compressFile(bytes)
		gzipped[OS_OFFSET] = OS_UNIX
		return {
			file,
			size: bytes.length,
			gzipSize: gzipped.length,
			gzipSha256: createHash('sha256').update(gzipped).digest('hex'),
		}
	})

writeFileSync(join(root, 'corpus.json'), `${JSON.stringify(entries, null, '\t')}\n`)
console.log(`${entries.length} files, ${entries.reduce((sum, entry) => sum + entry.size, 0)} bytes`)
