/**
 * Pre-rewritten HTML: a copy of each HTML file with root-relative URLs rewritten for one of the
 * addresses a site answers at. Each copy embeds its address's base path, so it lives per site under
 * `{did}/{rkey}/{prefix}{path}` and is never shared by content.
 */

/** For the shared host, `sites.<base>/<did>/<rkey>/`. */
export const SHARED_PATH_REWRITTEN_PREFIX = '.rewritten/'
/** For a site address, `<rkey>--<label>.sites.<base>/`, which is served from the root. */
export const SITE_ADDRESS_REWRITTEN_PREFIX = '.rewritten-rkey/'

export const REWRITTEN_HTML_PREFIXES = [SHARED_PATH_REWRITTEN_PREFIX, SITE_ADDRESS_REWRITTEN_PREFIX] as const
export type RewrittenHtmlPrefix = (typeof REWRITTEN_HTML_PREFIXES)[number]

/** Every pre-rewritten copy the cache writer keeps for a site, with the base path each one embeds. */
export function rewrittenHtmlVariants(
	did: string,
	rkey: string,
): ReadonlyArray<{ readonly prefix: RewrittenHtmlPrefix; readonly basePath: string }> {
	return [
		{ prefix: SHARED_PATH_REWRITTEN_PREFIX, basePath: `/${did}/${rkey}/` },
		{ prefix: SITE_ADDRESS_REWRITTEN_PREFIX, basePath: '/' },
	]
}

/** The prefix a site-relative path is a pre-rewritten copy under, or null for an original path. */
export function rewrittenHtmlPrefixOf(path: string): RewrittenHtmlPrefix | null {
	return REWRITTEN_HTML_PREFIXES.find((prefix) => path.startsWith(prefix)) ?? null
}

/** The original path a pre-rewritten copy was derived from; an original path is returned as is. */
export function originalOfRewrittenPath(path: string): string {
	const prefix = rewrittenHtmlPrefixOf(path)
	return prefix === null ? path : path.slice(prefix.length)
}
