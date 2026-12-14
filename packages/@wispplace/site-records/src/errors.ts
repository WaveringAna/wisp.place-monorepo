/**
 * What went wrong, as data. Callers map a kind to their own status and wording:
 * the server to HTTP statuses and its existing messages, the dashboard to its
 * own copy. Messages here are for logs and never contain user paths or upstream
 * error text.
 */
export type SiteRecordsErrorKind =
	/** The input broke a rule (`rule` says which). */
	| 'invalid'
	/** A file, the site, or a blob the PDS refused for its size. */
	| 'too_large'
	/** Someone else changed the site record first (compare-and-swap), or a copy target already exists. */
	| 'conflict'
	/** The site to copy does not exist. */
	| 'not_found'
	/** The caller's AbortSignal fired. */
	| 'aborted'
	/** Anything else: a PDS or transport failure, or an inconsistent record. `step` says where. */
	| 'failed'

/** The input rule an `invalid` error broke. */
export type InvalidRule =
	| 'not_a_file'
	| 'missing_path'
	| 'unsupported_path'
	| 'reserved_path'
	| 'duplicate_path'
	| 'bad_size'
	| 'size_mismatch'
	| 'site_name'
	| 'quota'
	| 'wispignore_too_large'
	| 'wispignore_too_many_patterns'
	| 'wispignore_unreadable'
	/** copySite was asked to copy a site onto itself. */
	| 'same_site'

/** Where a `failed` (or `too_large`) error happened. Safe to log. */
export type SiteRecordsStep =
	| 'read_existing'
	| 'read_file'
	| 'compress'
	| 'upload_blob'
	| 'plan_manifest'
	| 'write_subfs'
	| 'commit'
	| 'read_source'
	| 'transfer_blob'
	| 'copy_settings'
	| 'delete_root'

export interface SiteRecordsErrorDetails {
	rule?: InvalidRule
	step?: SiteRecordsStep
	/** The upstream HTTP status, when one caused this. */
	status?: number
	cause?: unknown
}

export class SiteRecordsError extends Error {
	readonly kind: SiteRecordsErrorKind
	readonly rule?: InvalidRule
	readonly step?: SiteRecordsStep
	readonly status?: number

	constructor(kind: SiteRecordsErrorKind, details: SiteRecordsErrorDetails = {}) {
		super(describe(kind, details), details.cause === undefined ? undefined : { cause: details.cause })
		this.name = 'SiteRecordsError'
		this.kind = kind
		if (details.rule) this.rule = details.rule
		if (details.step) this.step = details.step
		if (details.status !== undefined) this.status = details.status
	}
}

function describe(kind: SiteRecordsErrorKind, { rule, step }: SiteRecordsErrorDetails): string {
	const detail = rule ?? step
	return detail ? `${kind}: ${detail}` : kind
}

export function invalid(rule: InvalidRule): SiteRecordsError {
	return new SiteRecordsError('invalid', { rule })
}

export function failed(step: SiteRecordsStep, cause?: unknown): SiteRecordsError {
	return new SiteRecordsError('failed', { step, cause, status: upstreamStatus(cause) })
}

export function aborted(): SiteRecordsError {
	return new SiteRecordsError('aborted')
}

export function throwIfAborted(signal: AbortSignal | undefined): void {
	if (signal?.aborted) throw aborted()
}

/**
 * The HTTP status an adapter's error carries, if any. Repo adapters may throw
 * anything; the library reads `status` (number) and `error` (XRPC error name)
 * from it, which `@atproto/api` XRPCError, atcute's ClientResponseError and
 * {@link RepoError} all provide.
 */
export function upstreamStatus(error: unknown): number | undefined {
	const status = typeof error === 'object' && error !== null ? (error as { status?: unknown }).status : undefined
	return typeof status === 'number' && Number.isInteger(status) && status >= 400 && status <= 599 ? status : undefined
}

export function upstreamErrorName(error: unknown): string {
	const name = typeof error === 'object' && error !== null ? (error as { error?: unknown }).error : undefined
	return typeof name === 'string' ? name : ''
}

/** The record does not exist. Loose: a bare 404 counts, so use it only where a wrong guess is caught by a swap. */
export function isRecordMissing(error: unknown): boolean {
	return upstreamErrorName(error) === 'RecordNotFound' || upstreamStatus(error) === 404
}

/** The PDS said, by name, that the record does not exist. Strict: safe to act on by deleting. */
export function isRecordNotFound(error: unknown): boolean {
	return upstreamErrorName(error) === 'RecordNotFound'
}

export function isSwapConflict(error: unknown): boolean {
	const name = upstreamErrorName(error)
	return upstreamStatus(error) === 409 || name === 'InvalidSwap' || name === 'SwapConflict'
}

/** 419 is not standard, but some proxies in front of a PDS send it for oversized bodies. */
export function isTooLarge(error: unknown): boolean {
	const status = upstreamStatus(error)
	return status === 413 || status === 419
}

/** Turn anything thrown during `step` into a SiteRecordsError, keeping one that already is. */
export function asSiteRecordsError(error: unknown, step: SiteRecordsStep): SiteRecordsError {
	if (error instanceof SiteRecordsError) return error
	if (isTooLarge(error)) return new SiteRecordsError('too_large', { step, status: upstreamStatus(error), cause: error })
	return failed(step, error)
}
