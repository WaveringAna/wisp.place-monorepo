import { describe, expect, test } from 'bun:test'
import { MAX_FILE_COUNT, MAX_FILE_SIZE } from '@wispplace/constants/limits'
import { SiteRecordsError } from './errors'
import { displayLabel, isValidSiteName, MAX_SKIPPED_FILES_REPORTED, prepareSiteFiles, selectSiteFiles } from './files'
import { candidate } from './test-support'

const LIMITS = { maxTotalBytes: 300 * 1024 * 1024 }

function rejection(run: () => unknown): SiteRecordsError {
	try {
		run()
	} catch (error) {
		expect(error).toBeInstanceOf(SiteRecordsError)
		return error as SiteRecordsError
	}
	throw new Error('expected a SiteRecordsError')
}

const sized = (name: string, size: number) => ({
	name,
	size,
	type: 'text/plain',
	arrayBuffer: async () => new ArrayBuffer(size),
	text: async () => '',
})

describe('prepareSiteFiles', () => {
	test('rejects more files than the limit before reading any candidate', () => {
		const trap = new Proxy(
			{},
			{
				get: () => {
					throw new Error('touched')
				},
			},
		)
		expect(rejection(() => prepareSiteFiles(Array(MAX_FILE_COUNT + 1).fill(trap), LIMITS)).kind).toBe('too_large')
	})

	test('enforces the per-file and logical site size, at their exact bounds', () => {
		expect(prepareSiteFiles([sized('a', MAX_FILE_SIZE)], { maxTotalBytes: MAX_FILE_SIZE })).toHaveLength(1)
		expect(rejection(() => prepareSiteFiles([sized('a', MAX_FILE_SIZE + 1)], LIMITS)).kind).toBe('too_large')
		expect(rejection(() => prepareSiteFiles([sized('a', 6), sized('b', 5)], { maxTotalBytes: 10 })).kind).toBe(
			'too_large',
		)
		expect(prepareSiteFiles([sized('a', 5), sized('b', 5)], { maxTotalBytes: 10 })).toHaveLength(2)
		expect(rejection(() => prepareSiteFiles([], { maxTotalBytes: -1 })).rule).toBe('quota')
	})

	test('names the rule each bad candidate breaks', () => {
		const cases: Array<[unknown[], string]> = [
			[['not a file'], 'not_a_file'],
			[[candidate('../x')], 'unsupported_path'],
			[[candidate('a//b')], 'unsupported_path'],
			[[candidate('a\\b')], 'unsupported_path'],
			[[candidate('/abs')], 'unsupported_path'],
			[[candidate(`a${'\u0001'}b`)], 'unsupported_path'],
			[[candidate('x'.repeat(5000))], 'unsupported_path'],
			[[{ ...sized('a', 1), size: -1 }], 'bad_size'],
			[[{ ...sized('a', 1), size: 1.5 }], 'bad_size'],
			[[candidate('__subfs_1')], 'reserved_path'],
			[[candidate('dir/__SUBFS_x/a')], 'reserved_path'],
			[[candidate('＿＿subfs_1')], 'reserved_path'],
			[[candidate('__proto__/a.html')], 'reserved_path'],
			[[candidate('constructor')], 'reserved_path'],
			[[candidate('a.html'), candidate('a.html')], 'duplicate_path'],
			[[candidate('a'), candidate('a/b.html')], 'duplicate_path'],
		]
		for (const [candidates, rule] of cases) {
			const error = rejection(() => prepareSiteFiles(candidates, LIMITS))
			expect(error).toMatchObject({ kind: 'invalid', rule })
			expect(error.message).not.toContain('xxxx')
		}
	})

	test('strips the folder a directory picker adds, and only that', () => {
		const picked = [
			candidate('a.html', 'a', 'text/html', 'site/a.html'),
			candidate('b.css', 'b', 'text/css', 'site/css/b.css'),
		]
		expect(prepareSiteFiles(picked, LIMITS).map((file) => file.path)).toEqual(['a.html', 'css/b.css'])
		const named = [candidate('site/a.html'), candidate('site/b.html')]
		expect(prepareSiteFiles(named, LIMITS).map((file) => file.path)).toEqual(['site/a.html', 'site/b.html'])
		const mixed = [candidate('a.html', 'a', 'text/html', 'site/a.html'), candidate('site/b.html')]
		expect(prepareSiteFiles(mixed, LIMITS).map((file) => file.path)).toEqual(['site/a.html', 'site/b.html'])
		// A stripped path is checked again: the picker folder cannot hide a reserved name.
		const hidden = [candidate('x', 'a', 'text/plain', 'site/__subfs_2')]
		expect(rejection(() => prepareSiteFiles(hidden, LIMITS)).rule).toBe('reserved_path')
	})

	test('keeps a usable MIME type and replaces an unusable one', () => {
		const [ok, empty, control, huge] = prepareSiteFiles(
			[
				candidate('a.html', 'a', 'text/html; charset=utf-8'),
				candidate('b', 'b', ''),
				{ ...sized('c', 1), type: 'text/plain\n' },
				{ ...sized('d', 1), type: `text/${'x'.repeat(300)}` },
			],
			LIMITS,
		)
		expect(ok!.mimeType).toBe('text/html; charset=utf-8')
		for (const file of [empty, control, huge]) expect(file!.mimeType).toBe('application/octet-stream')
	})
})

describe('selectSiteFiles', () => {
	test('applies the default ignore patterns and bounds the skipped report', async () => {
		const files = prepareSiteFiles(
			[
				...Array.from({ length: 60 }, (_, index) => candidate(`node_modules/${index}.js`)),
				candidate('index.html'),
				candidate('.git/HEAD'),
				candidate('.env'),
				candidate('a/.DS_Store'),
			],
			LIMITS,
		)
		const selected = await selectSiteFiles(files)
		expect(selected.files.map((file) => file.path)).toEqual(['index.html'])
		expect(selected.skipped).toHaveLength(MAX_SKIPPED_FILES_REPORTED)
		expect(selected.skippedCount).toBe(63)
		expect(selected.skipped[0]).toEqual({ name: 'node_modules/0.js', reason: 'matched ignore pattern' })
	})

	test('.wispignore adds patterns, but can neither re-include a default nor publish itself', async () => {
		const files = prepareSiteFiles(
			[
				candidate('.wispignore', 'drafts/**\n# comment\n\n!node_modules/**\n!.env\n'),
				candidate('drafts/a.md'),
				candidate('node_modules/x.js'),
				candidate('.env'),
				candidate('nested/.wispignore', 'index.html'),
				candidate('index.html'),
			],
			LIMITS,
		)
		const selected = await selectSiteFiles(files)
		expect(selected.files.map((file) => file.path)).toEqual(['index.html'])
		expect(selected.skippedCount).toBe(5)
	})

	test('rejects an oversized, overlong or unreadable .wispignore', async () => {
		const big = prepareSiteFiles([candidate('.wispignore', 'x'.repeat(64 * 1024 + 1))], LIMITS)
		await expect(selectSiteFiles(big)).rejects.toMatchObject({ rule: 'wispignore_too_large' })
		const many = prepareSiteFiles(
			[candidate('.wispignore', Array.from({ length: 1001 }, (_, i) => `p${i}`).join('\n'))],
			LIMITS,
		)
		await expect(selectSiteFiles(many)).rejects.toMatchObject({ rule: 'wispignore_too_many_patterns' })
		const broken = prepareSiteFiles(
			[
				{
					...sized('.wispignore', 3),
					text: async () => {
						throw new Error('io')
					},
				},
			],
			LIMITS,
		)
		await expect(selectSiteFiles(broken)).rejects.toMatchObject({ rule: 'wispignore_unreadable' })
	})
})

describe('names and labels', () => {
	test('site names are record keys, never paths', () => {
		for (const name of ['site', 'my-site_2', 'a.b~c:d']) expect(isValidSiteName(name)).toBe(true)
		for (const name of ['', '.', '..', 'a/b', 'a\\b', 'a\0b', 'a b', 'x'.repeat(513), 'ü'])
			expect(isValidSiteName(name)).toBe(false)
	})

	test('labels keep both ends of a long path within 160 characters', () => {
		expect(displayLabel('short.txt')).toBe('short.txt')
		const long = `${'a'.repeat(200)}/end.html`
		expect(displayLabel(long).length).toBeLessThanOrEqual(160)
		expect(displayLabel(long).endsWith('end.html')).toBe(true)
	})
})
