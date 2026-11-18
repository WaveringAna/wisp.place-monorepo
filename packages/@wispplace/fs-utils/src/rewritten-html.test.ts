import { describe, expect, test } from 'bun:test'
import { originalOfRewrittenPath, rewrittenHtmlPrefixOf, rewrittenHtmlVariants } from './rewritten-html'

describe('pre-rewritten HTML paths', () => {
	test('one copy per address, each with the base path that address serves the site under', () => {
		expect(rewrittenHtmlVariants('did:plc:x', 'blog')).toEqual([
			{ prefix: '.rewritten/', basePath: '/did:plc:x/blog/' },
			{ prefix: '.rewritten-rkey/', basePath: '/' },
		])
	})

	test.each([
		['.rewritten/a/index.html', '.rewritten/', 'a/index.html'],
		['.rewritten-rkey/a/index.html', '.rewritten-rkey/', 'a/index.html'],
		['a/index.html', null, 'a/index.html'],
		['.rewrittenx/a.html', null, '.rewrittenx/a.html'],
	])('%s has prefix %p and original %s', (path, prefix, original) => {
		expect<string | null>(rewrittenHtmlPrefixOf(path)).toBe(prefix)
		expect(originalOfRewrittenPath(path)).toBe(original)
	})
})
