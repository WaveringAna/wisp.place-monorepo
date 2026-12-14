import type { ReactNode } from 'react'
import type { Account } from '../accounts/types'

interface BandProps {
	account: Account
	/** How many columns the sheet has. */
	span: number
	supporter?: boolean
	/** What the account has here: "31 sites", "8 claimed". */
	meta?: ReactNode
}

/**
 * The line an account's rows sit under once several accounts are signed in, whether the sheet
 * lists all of them or one. It is not a stop for the row cursor: j and k run straight through it.
 */
export const Band = ({ account, span, supporter, meta }: BandProps) => (
	<tr className="band">
		<td colSpan={span}>
			<span className="band-line">
				<strong>@{account.handle}</strong>
				{supporter && <span title="supporter">♡</span>}
				{meta && <span>{meta}</span>}
			</span>
		</td>
	</tr>
)

/** A full-width line inside a sheet: an account still loading, one that failed, or one with nothing. */
export const BandNote = ({ span, children }: { span: number; children: ReactNode }) => (
	<tr>
		<td colSpan={span} className="text-xs">
			{children}
		</td>
	</tr>
)

/** The note under a band whose account is still loading, or could not be loaded. */
export const BandState = ({
	span,
	what,
	state,
	error,
}: {
	span: number
	/** "sites", "domains": what could not be loaded. */
	what: string
	state: 'loading' | 'failed' | 'ready'
	error?: string
}) => {
	if (state === 'ready') return null
	return (
		<BandNote span={span}>
			{state === 'loading' ? (
				<>
					<span className="spin" aria-hidden="true">
						◐
					</span>{' '}
					loading…
				</>
			) : (
				<span className="text-bad">
					✗ could not load its {what}
					{error && `: ${error}`}
				</span>
			)}
		</BandNote>
	)
}
