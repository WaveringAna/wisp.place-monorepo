import { describe, expect, test } from 'bun:test'
import { isRewrittenHtmlPath, originalOfRewrittenPath, sharedPathBasePath } from './rewritten-html'

describe('pre-rewritten HTML paths', () => {
	test('the copy embeds the base path the shared host serves the site under', () => {
		expect(sharedPathBasePath('did:plc:x', 'blog')).toBe('/did:plc:x/blog/')
	})

	test.each([
		['.rewritten/a/index.html', true, 'a/index.html'],
		['a/index.html', false, 'a/index.html'],
		['.rewrittenx/a.html', false, '.rewrittenx/a.html'],
	])('%s is rewritten: %p, original %s', (path, rewritten, original) => {
		expect(isRewrittenHtmlPath(path)).toBe(rewritten)
		expect(originalOfRewrittenPath(path)).toBe(original)
	})
})
