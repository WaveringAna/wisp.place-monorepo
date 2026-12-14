import type { Account } from '../accounts/types'
import { errorText } from '../api/errors'
import { Notice } from '../ui'

/** One line per account a list could not be loaded for; the other accounts' rows stay on screen. */
export const LoadFailures = ({
	what,
	failed,
}: {
	what: string
	failed: readonly { account: Account; error: Error }[]
}) => (
	<>
		{failed.map(({ account, error }) => (
			<Notice key={account.did} tone="bad">
				could not load {what} for @{account.handle}: {errorText(error)}
			</Notice>
		))}
	</>
)
