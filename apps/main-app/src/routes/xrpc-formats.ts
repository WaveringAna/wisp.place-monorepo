/**
 * Lexicon string formats for values the server built or stored itself. The
 * router validates what clients send; these name what the server sends back,
 * and throw rather than answer a value that does not have the format.
 */

/** A lexicon `uri`-format string: an absolute URI with a scheme. */
export type LexiconUri = `${string}:${string}`
export type LexiconDid = `did:${string}:${string}`
export type LexiconNsid = `${string}.${string}.${string}`

const DID = /^did:[a-z]+:[a-zA-Z0-9._:%-]+$/
const NSID = /^[a-zA-Z][a-zA-Z0-9-]*(\.[a-zA-Z0-9-]+)+\.[a-zA-Z][a-zA-Z0-9]*$/

/** An absolute URL the origin helpers built, as the lexicon's `uri` type. */
export const lexiconUri = (url: string): LexiconUri => {
	if (!URL.canParse(url)) throw new TypeError(`not an absolute URL: ${url}`)
	return url as LexiconUri
}

export const lexiconDid = (value: string): LexiconDid => {
	if (!DID.test(value)) throw new TypeError(`not a DID: ${value}`)
	return value as LexiconDid
}

export const lexiconNsid = (value: string): LexiconNsid => {
	if (!NSID.test(value)) throw new TypeError(`not an NSID: ${value}`)
	return value as LexiconNsid
}
