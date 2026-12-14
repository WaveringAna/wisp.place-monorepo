import { type ReactNode, useEffect, useState } from 'react'
import type { Sessions } from '../accounts/types'
import { errorText } from '../api/errors'

/** The card a sign-in shows while nobody is signed in: the wordmark and one message. */
const SignInCard = ({ children }: { children: ReactNode }) => (
	<main className="grid h-dvh place-items-center px-4">
		<div className="sheet w-full max-w-md px-5 py-4" role="status">
			<a href="/" className="flex items-center gap-2 font-display text-xl font-bold text-ink hover:no-underline">
				<img src="/fairy.webp" alt="" width={21} height={32} />
				wisp.place
			</a>
			{children}
		</div>
	</main>
)

/** A sign-in that could not start or could not finish, with the way back to try again. */
export const SignInFailed = ({ what, failure }: { what: string; failure: string }) => (
	<SignInCard>
		<p className="mt-3 text-bad">
			✗ {what}: {failure}
		</p>
		<p className="hint mt-2">
			<a href="/">back to wisp.place</a> to try another handle
		</p>
	</SignInCard>
)

interface SignInEntryProps {
	sessions: Sessions
	/** `handle=…` from the landing page's sign-in, or `pds=…` (with `create` for a new account, `sso=github` for GitHub). */
	request: URLSearchParams
}

/**
 * The stop between the landing page and an account's own server. The landing page cannot start a
 * sign-in itself: the dashboard is the OAuth client, so the request has to leave from its page.
 * Nothing to do here but wait, or say why it could not go.
 */
export function SignInEntry({ sessions, request }: SignInEntryProps) {
	const identifier = request.get('handle')?.trim() || request.get('pds')?.trim() || ''
	const [failure, setFailure] = useState<string | null>(identifier ? null : 'no handle was given')

	useEffect(() => {
		if (!identifier) return
		// A server is named by its address; one given without a scheme is https, and a local one may say http.
		const server = /^https?:\/\//i.test(identifier) ? identifier : `https://${identifier}`
		const target = request.has('pds') && !request.has('handle') ? server : identifier
		sessions
			.signIn(target, {
				returnTo: '/editor',
				create: request.has('create'),
				sso: request.get('sso') === 'github' ? 'github' : undefined,
			})
			.catch((error: unknown) => setFailure(errorText(error)))
	}, [identifier, request, sessions])

	if (failure) return <SignInFailed what="could not start signing in" failure={failure} />
	return (
		<SignInCard>
			<p className="mt-3 text-ink-soft">
				<span className="spin" aria-hidden="true">
					◐
				</span>{' '}
				taking you to {identifier.replace(/^@/, '')} to sign in…
			</p>
		</SignInCard>
	)
}
