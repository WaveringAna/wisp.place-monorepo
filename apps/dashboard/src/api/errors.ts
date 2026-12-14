import { ClientResponseError } from '@atcute/client'
import { SessionExpiredError } from '../accounts/types'

/** What an XRPC failure was, by the name the server gave it: `NotFound`, `AlreadyClaimed`, `InvalidSwap`. */
export const errorName = (error: unknown): string | null => (error instanceof ClientResponseError ? error.error : null)

export const errorStatus = (error: unknown): number | null =>
	error instanceof ClientResponseError ? error.status : null

/** True when the error is the server saying exactly this. */
export const isXrpcError = (error: unknown, name: string): boolean => errorName(error) === name

/**
 * A sentence for the status line. Servers' own descriptions are shown when they give one; they are
 * written for people (see main-app's xrpc errors).
 */
export function errorText(error: unknown): string {
	if (error instanceof SessionExpiredError) return 'this account needs to sign in again'
	if (error instanceof ClientResponseError) {
		if (error.status === 502 || error.error === 'UpstreamFailure') return 'wisp.place could not be reached'
		return error.description || error.error || `the server answered ${error.status}`
	}
	if (error instanceof TypeError) return 'the network request failed'
	return error instanceof Error ? error.message : 'something went wrong'
}
