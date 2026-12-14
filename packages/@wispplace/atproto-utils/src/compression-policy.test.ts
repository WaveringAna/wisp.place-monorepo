import { describe, expect, test } from 'bun:test'
import { createRequire } from 'node:module'
import { charsets } from 'mime-types'
import { isTextMimeType } from './compression'
import { GZIP_COMPRESSIBLE_MIME_PREFIXES, isTextMimeTypeInGzipDomain, shouldCompressFile } from './compression-policy'

/**
 * `isTextMimeTypeInGzipDomain` replaces the mime-types lookup for browser
 * bundles. It only has to agree inside the domain the base64 fallback asks
 * about: types `shouldCompressFile` accepts. That domain is infinite (any
 * suffix or parameter), but the lookup only distinguishes mime-db keys from
 * everything else, so checking every mime-db key in the domain plus the
 * non-key shapes covers it.
 */
// The mime-db that mime-types itself loads, not whichever copy a bare import finds.
const db: Record<string, { charset?: string }> = createRequire(require.resolve('mime-types'))('mime-db')

describe('isTextMimeTypeInGzipDomain', () => {
	const keys = Object.keys(db).filter((type) => shouldCompressFile(type))

	test('the domain is what the gzip policy accepts', () => {
		expect(keys.length).toBeGreaterThan(GZIP_COMPRESSIBLE_MIME_PREFIXES.length)
		for (const prefix of GZIP_COMPRESSIBLE_MIME_PREFIXES) expect(shouldCompressFile(prefix)).toBe(true)
	})

	test('agrees with mime-types for every mime-db type in the domain, with and without parameters', () => {
		const variants = (type: string) => [
			type,
			`${type};charset=utf-8`,
			`${type}; charset=iso-8859-1`,
			`${type} ; q=1`,
			`${type}\t`,
			`${type}Z`, // a mixed-case suffix outside mime-db
			`${type}-unknown`,
			`${type}+xml`,
			`${type}/extra`,
		]
		let checked = 0
		for (const key of [...keys, ...GZIP_COMPRESSIBLE_MIME_PREFIXES]) {
			for (const type of variants(key)) {
				if (!shouldCompressFile(type)) continue
				expect([type, isTextMimeTypeInGzipDomain(type)]).toEqual([type, isTextMimeType(type)])
				expect(isTextMimeType(type)).toBe(charsets.lookup(type) === 'UTF-8')
				checked++
			}
		}
		expect(checked).toBeGreaterThan(keys.length * 5)
	})

	test('agrees on random suffixes after every compressible prefix', () => {
		const alphabet = 'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+-.;= /\t'
		for (const prefix of GZIP_COMPRESSIBLE_MIME_PREFIXES) {
			for (let round = 0; round < 300; round++) {
				let suffix = ''
				for (let i = 0; i < round % 12; i++) suffix += alphabet[Math.floor(Math.random() * alphabet.length)]
				const type = prefix + suffix
				expect([type, isTextMimeTypeInGzipDomain(type)]).toEqual([type, isTextMimeType(type)])
			}
		}
	})
})
