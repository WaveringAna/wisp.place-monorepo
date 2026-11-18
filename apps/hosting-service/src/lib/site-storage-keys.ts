import type { SiteCache } from '@wispplace/database'
import {
	type FileObjects,
	normalizeFileCids,
	normalizeFileObjects,
	type RewrittenHtmlPrefix,
	rewrittenHtmlPrefixOf,
	SHARED_PATH_REWRITTEN_PREFIX,
} from '@wispplace/fs-utils'

/** What hosting knows about a site's files: the manifest CIDs and where each body lives in storage. */
export interface SiteManifest {
	readonly fileCids: Record<string, string>
	/** path -> CAS key. A manifest path with no entry has no stored body yet (see resolveStorageKey). */
	readonly fileObjects: FileObjects | null
}

/** The manifest file serving reads a site's bodies through, built from its `site_cache` row. */
export function buildSiteManifest(siteCache: SiteCache): SiteManifest {
	// The owner's PDS confirmed the record is gone: serve it like a deleted site
	// (an empty manifest, so every path 404s) while the files await the sweeper.
	if (siteCache.absent_since !== null && siteCache.absent_since !== undefined) {
		return { fileCids: {}, fileObjects: null }
	}
	return {
		fileCids: normalizeFileCids(siteCache.file_cids).value,
		// One snapshot with the CIDs: a body is only read from the key its own manifest names.
		fileObjects: normalizeFileObjects(siteCache.file_objects),
	}
}

function stripLeadingSlash(path: string): string {
	return path.startsWith('/') ? path.slice(1) : path
}

/**
 * Pre-rewritten HTML embeds the base path of one address the site answers at, so it cannot be shared
 * by content and lives per site, under `{did}/{rkey}/{prefix}{path}`.
 */
export function rewrittenStorageKey(
	did: string,
	rkey: string,
	path: string,
	prefix: RewrittenHtmlPrefix = SHARED_PATH_REWRITTEN_PREFIX,
): string {
	return `${did}/${rkey}/${prefix}${stripLeadingSlash(path)}`
}

/**
 * Where the body for one path is stored, or null when the site has no stored body for it (not yet
 * converted, or mid-update). Callers treat null exactly like a missing object, which is a repair
 * request and never a read of some other key. Everything except pre-rewritten HTML comes from the
 * site's own `file_objects`.
 */
export function resolveStorageKey(
	did: string,
	rkey: string,
	filePath: string,
	fileObjects: FileObjects | null,
): string | null {
	const path = stripLeadingSlash(filePath)
	const rewrittenPrefix = rewrittenHtmlPrefixOf(path)
	if (rewrittenPrefix !== null) {
		return rewrittenStorageKey(did, rkey, path.slice(rewrittenPrefix.length), rewrittenPrefix)
	}
	// Own-property only: manifest paths are user data, so "constructor" must not find Object.prototype's.
	if (fileObjects && Object.getOwnPropertyDescriptor(fileObjects, path) !== undefined) {
		return fileObjects[path] as string
	}
	return null
}
