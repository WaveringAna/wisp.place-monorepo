/**
 * Pre-rewritten HTML: a copy of each HTML file with root-relative URLs rewritten for the shared host,
 * `sites.<base>/<did>/<rkey>/`. The copy embeds the site's own base path, so it lives per site under
 * `{did}/{rkey}/.rewritten/{path}` and is never shared by content. A site address and a custom domain
 * serve the site from the root, so they read the original HTML.
 */

export const SHARED_PATH_REWRITTEN_PREFIX = '.rewritten/'

/** The base path the shared host serves a site under, which its pre-rewritten copy embeds. */
export function sharedPathBasePath(did: string, rkey: string): string {
	return `/${did}/${rkey}/`
}

/** Whether a site-relative path is a pre-rewritten copy rather than an original path. */
export function isRewrittenHtmlPath(path: string): boolean {
	return path.startsWith(SHARED_PATH_REWRITTEN_PREFIX)
}

/** The original path a pre-rewritten copy was derived from; an original path is returned as is. */
export function originalOfRewrittenPath(path: string): string {
	return isRewrittenHtmlPath(path) ? path.slice(SHARED_PATH_REWRITTEN_PREFIX.length) : path
}
