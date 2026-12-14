import type { Did } from '@atcute/lexicons'
import { setActor } from '../accounts/scope'
import type { Account } from '../accounts/types'
import { useScope } from '../services'
import { SelectField } from '../ui'

/**
 * Who a form acts as. With one account there is no question. With several the form always says:
 * while the pane lists everyone it can be changed, while it lists one account it is that one.
 */
export function useActingAs() {
	const { actor, accounts, scope, several } = useScope()
	return {
		actor,
		/** More than one account could be meant: show {@link ActingAsField}. */
		several,
		/** The pane lists one account, and its forms act as that one. */
		locked: scope !== 'all',
		choices: accounts.filter((account) => account.status === 'ready'),
	}
}

export type ActingAs = ReturnType<typeof useActingAs>

interface ActingAsFieldProps {
	acting: ActingAs
	className?: string
	/** Keeps the select level with a neighbour that has a hint line under it. */
	hint?: string
}

/**
 * The account picker at the start of a form. It keeps its place whichever accounts the pane
 * lists, so the form beside it never changes shape.
 */
export function ActingAsField({ acting, className, hint }: ActingAsFieldProps) {
	if (!acting.several) return null
	return (
		<SelectField
			label="as"
			className={className}
			hint={hint}
			disabled={acting.locked}
			value={acting.actor?.did ?? ''}
			onChange={(event) => setActor(event.target.value as Did)}
		>
			{acting.choices.map((account: Account) => (
				<option key={account.did} value={account.did}>
					@{account.handle}
				</option>
			))}
		</SelectField>
	)
}
