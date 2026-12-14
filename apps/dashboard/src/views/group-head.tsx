import { errorText } from '../api/errors'
import type { Group } from '../data/groups'
import { Band, BandNote, BandState } from './band'

interface GroupHeadProps {
	group: Pick<Group<unknown>, 'account' | 'state' | 'error'>
	span: number
	supporter: boolean | undefined
	/** "2 webhooks": what the account has here, once it has answered. */
	meta: string
	/** What could not be loaded: "webhooks". */
	what: string
	/** Said under the band of an account that holds none. */
	none: string
	holds: number
}

/** An account's band in a sheet, and under it why there are no rows when there are none. */
export const GroupHead = ({ group, span, supporter, meta, what, none, holds }: GroupHeadProps) => (
	<>
		<Band account={group.account} span={span} supporter={supporter} meta={group.state === 'ready' && meta} />
		<BandState span={span} what={what} state={group.state} error={group.error && errorText(group.error)} />
		{group.state === 'ready' && holds === 0 && (
			<BandNote span={span}>
				<span className="absent">{none}</span>
			</BandNote>
		)}
	</>
)
