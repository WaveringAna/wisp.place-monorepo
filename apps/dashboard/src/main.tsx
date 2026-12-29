import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import { createOAuthSessions } from './accounts/oauth-sessions'
import type { Sessions } from './accounts/types'
import { errorText } from './api/errors'
import { siteCodec } from './api/site-codec'
import { App } from './app'
import { readConfig } from './config'
import { createBrowserQueryClient } from './data/site-cache'
import { pageGzip } from './gzip/page'
import { createServices } from './services'
import { notify } from './store'
import { SignInEntry, SignInFailed } from './views/sign-in-entry'

/** Where an account's server sends the browser back to (main-app's DASHBOARD_REDIRECT_PATH). */
const SIGNED_IN_PATH = '/editor/signed-in'
/** Where the landing page sends someone who typed a handle: `/editor/sign-in?handle=…`, or `?pds=…&create`. */
const SIGN_IN_PATH = '/editor/sign-in'

const container = document.getElementById('app')
if (!container) throw new Error('the dashboard root #app is missing')
const root = createRoot(container)

const config = readConfig()
const sessions = createOAuthSessions(config)

const SIGN_IN_UNFINISHED = 'could not finish signing in'

/**
 * Finishes a sign-in the account's server just sent back. The answer is taken off the address bar
 * before anything else, so a reload or the back button cannot present it a second time. Resolves to
 * why it could not be finished, or null when it was.
 */
async function finishSignIn(sessions: Sessions): Promise<string | null> {
	const answer = new URLSearchParams(window.location.hash.slice(1) || window.location.search)
	window.history.replaceState(null, '', '/editor#accounts')
	try {
		const { did, returnTo } = await sessions.completeSignIn(answer)
		if (returnTo) window.history.replaceState(null, '', returnTo)
		const handle = sessions.accounts.get().find((account) => account.did === did)?.handle
		notify.ok(`signed in${handle && handle !== did ? ` as @${handle}` : ''}`)
		return null
	} catch (error) {
		return errorText(error)
	}
}

const { pathname, search } = window.location
if (pathname === SIGN_IN_PATH) {
	root.render(
		<StrictMode>
			<SignInEntry sessions={sessions} request={new URLSearchParams(search)} />
		</StrictMode>,
	)
} else {
	const failure = pathname === SIGNED_IN_PATH ? await finishSignIn(sessions) : null
	if (failure !== null && sessions.accounts.get().length === 0) {
		// With nobody signed in the dashboard would leave for the landing page, and the reason with it.
		root.render(
			<StrictMode>
				<SignInFailed what={SIGN_IN_UNFINISHED} failure={failure} />
			</StrictMode>,
		)
	} else {
		if (failure !== null) notify.error(`${SIGN_IN_UNFINISHED}: ${failure}`)
		root.render(
			<StrictMode>
				<App
					queryClient={createBrowserQueryClient(sessions.accounts)}
					services={createServices({ config, sessions, codec: siteCodec(pageGzip()) })}
				/>
			</StrictMode>,
		)
	}
}
