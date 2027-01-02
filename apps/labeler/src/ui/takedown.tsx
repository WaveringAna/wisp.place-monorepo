import { useEffect, useRef, useState } from 'react'
import { CSAM, isPublicReason, NCII, OTHER, PUBLIC_REASONS, type Reason } from '../reasons'
import { isDid, labelName } from './format'

export type Takedown = { subject: string; what: string; reason?: Reason; note?: string }

const CHOICES: readonly Reason[] = [...PUBLIC_REASONS, NCII, CSAM, OTHER]

/** Who will know the reason, and what else it does. */
function consequence(reason: Reason): string {
	if (isPublicReason(reason)) return `Everybody can see the label “${reason}”. It is lifted with the takedown.`
	if (reason === CSAM)
		return 'Only moderators can see why. It also goes on hold: nothing is fetched or thrown away, and it cannot be restored from here. It has to be reported to NCMEC.'
	return 'Everybody can see that it is taken down. Only moderators can see why.'
}

/** Asks what kind it was before anything is taken down. */
export function TakedownDialog(props: {
	request: Takedown
	onConfirm: (reason: Reason, note: string) => void
	onCancel: () => void
}) {
	const { request } = props
	const ref = useRef<HTMLDialogElement>(null)
	const [reason, setReason] = useState<Reason | null>(request.reason ?? null)
	const [note, setNote] = useState(request.note ?? '')
	useEffect(() => {
		ref.current?.showModal()
		ref.current?.querySelector<HTMLInputElement>(':checked')?.focus()
	}, [])
	const account = isDid(request.subject)
	return (
		<dialog ref={ref} className="dialog" onClose={props.onCancel}>
			<form
				method="dialog"
				onSubmit={(event) => {
					event.preventDefault()
					if (reason) props.onConfirm(reason, note.trim())
				}}
			>
				<h2>Take down {account ? 'account' : 'site'}?</h2>
				<p>
					<strong>{request.what}</strong>{' '}
					{account
						? 'and every site of the account stop being served within about 10 seconds.'
						: 'stops being served within about 10 seconds.'}
				</p>
				<fieldset className="reasons">
					<legend>what is it?</legend>
					{CHOICES.map((choice) => (
						<label key={choice}>
							<input
								type="radio"
								name="reason"
								required
								checked={reason === choice}
								onChange={() => setReason(choice)}
							/>
							{labelName(choice)}
						</label>
					))}
				</fieldset>
				{reason && <p className="consequence">{consequence(reason)}</p>}
				<label className="field">
					<span>note, for moderators</span>
					<textarea required value={note} onChange={(event) => setNote(event.target.value)} rows={2} />
				</label>
				<div className="dialog-actions">
					<button type="button" onClick={() => ref.current?.close()}>
						cancel
					</button>
					<button type="submit" className="danger solid" disabled={!reason || note.trim() === ''}>
						take down
					</button>
				</div>
			</form>
		</dialog>
	)
}
