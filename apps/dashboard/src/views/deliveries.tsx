import { useIsFetching, useQueryClient } from '@tanstack/react-query'
import { Fragment, useState } from 'react'
import { useAccountStatuses } from '../data/account'
import { groupByAccount } from '../data/groups'
import { keys } from '../data/query'
import { useDeliveries } from '../data/webhooks'
import { timeAgo } from '../format'
import {
	type Delivery,
	type DeliveryView,
	deliveryFailed,
	type SortColumn,
	type SortDirection,
	visibleDeliveries,
} from '../model/webhooks'
import { useScope } from '../services'
import { Button, Empty, Input, Section, Segmented, Sheet, SkeletonRows, Status } from '../ui'
import { GroupHead } from './group-head'
import { LoadFailures } from './load-failures'

const COLUMNS: { column: SortColumn; label: string; width?: string; className?: string }[] = [
	{ column: 'status', label: 'status', width: '6.5rem' },
	{ column: 'eventKind', label: 'event', width: '5.5rem' },
	{ column: 'eventCollection', label: 'collection' },
	{ column: 'url', label: 'endpoint', width: '38%', className: 'max-md:hidden' },
	{ column: 'deliveredAt', label: 'when', width: '6.5rem' },
]

const STATUSES = [
	{ value: 'all', label: 'all' },
	{ value: 'ok', label: 'ok' },
	{ value: 'failed', label: 'failed' },
] as const

const deliveryKey = (delivery: Delivery) =>
	`${delivery.did}:${delivery.rkey}:${delivery.eventRkey}:${delivery.deliveredAt}`

export function Deliveries() {
	const { accounts, shown, several } = useScope()
	const statuses = useAccountStatuses(accounts)
	const deliveries = useDeliveries(accounts)
	const client = useQueryClient()
	const [view, setView] = useState<DeliveryView>({
		query: '',
		status: 'all',
		column: 'deliveredAt',
		direction: 'descending',
	})
	const all = deliveries.rows.filter((delivery) => shown.some((account) => account.did === delivery.did))
	const visible = visibleDeliveries(all, view)
	const groups = groupByAccount(shown, deliveries, visible)
	const listed = new Set(shown.map((account) => JSON.stringify(keys.deliveries(account.did))))
	const refreshing = useIsFetching({ predicate: (query) => listed.has(JSON.stringify(query.queryKey)) }) > 0
	const filtering = view.query.trim() !== '' || view.status !== 'all'
	const span = COLUMNS.length

	// Clicking the sorted column flips it; a new column starts newest-first for time, a→z otherwise.
	const sortBy = (column: SortColumn) =>
		setView((previous) => {
			const flipped: SortDirection = previous.direction === 'ascending' ? 'descending' : 'ascending'
			const fresh: SortDirection = column === 'deliveredAt' ? 'descending' : 'ascending'
			return { ...previous, column, direction: previous.column === column ? flipped : fresh }
		})

	const refresh = () =>
		Promise.all(shown.map((account) => client.invalidateQueries({ queryKey: keys.deliveries(account.did) })))

	const columns = COLUMNS.map(({ column, label, width, className }) => ({
		name: column,
		width,
		className,
		align: column === 'deliveredAt' ? ('right' as const) : ('left' as const),
		sort: view.column === column ? view.direction : undefined,
		label: (
			<button type="button" onClick={() => sortBy(column)} className="hover:text-ink">
				{label}
				{view.column === column && (view.direction === 'ascending' ? ' ↑' : ' ↓')}
			</button>
		),
	}))

	const row = (delivery: Delivery) => (
		<tr key={deliveryKey(delivery)}>
			<td>{deliveryFailed(delivery) ? <Status tone="bad">failed</Status> : <Status tone="ok">ok</Status>}</td>
			<td>{delivery.eventKind}</td>
			<td className="max-w-0 truncate" title={delivery.eventCollection}>
				{delivery.eventCollection || '·'}
			</td>
			<td className="max-w-0 truncate max-md:hidden" title={delivery.url}>
				{delivery.url}
			</td>
			<td className="num whitespace-nowrap text-xs">{timeAgo(delivery.deliveredAt)}</td>
		</tr>
	)

	// With several accounts the filters and bands stay whatever is listed, so the section keeps its shape.
	const showList = several ? !deliveries.isPending : all.length > 0

	return (
		<Section
			title="recent deliveries"
			meta={
				!deliveries.isPending &&
				(visible.length === all.length ? `${all.length}` : `${visible.length} of ${all.length}`)
			}
			actions={
				<Button variant="ghost" busy={refreshing} onClick={refresh}>
					refresh
				</Button>
			}
		>
			{deliveries.isPending && <SkeletonRows count={3} />}
			{!several && <LoadFailures what="deliveries" failed={deliveries.failed} />}
			{!several && deliveries.isSettled && deliveries.failed.length === 0 && all.length === 0 && (
				<Empty>no deliveries yet, they show up here once a webhook fires</Empty>
			)}
			{showList && (
				<>
					<div className="my-3 flex flex-wrap items-center gap-3">
						<Input
							aria-label="filter by collection or endpoint"
							placeholder="filter by collection or endpoint"
							value={view.query}
							onChange={(event) => setView((previous) => ({ ...previous, query: event.target.value }))}
							className="max-w-xs"
						/>
						<Segmented
							label="delivery status"
							options={STATUSES}
							value={view.status}
							onChange={(status) => setView((previous) => ({ ...previous, status }))}
						/>
					</div>
					<Sheet
						columns={columns}
						foot={all.length > 0 && visible.length === 0 ? 'nothing matches those filters' : undefined}
					>
						{several
							? groups.map((group) => (
									<Fragment key={group.account.did}>
										<GroupHead
											group={group}
											span={span}
											supporter={statuses.get(group.account.did)?.supporter}
											meta={`${group.rows.length}`}
											what="deliveries"
											none={filtering ? 'nothing matches' : 'no deliveries yet'}
											holds={group.rows.length}
										/>
										{group.rows.map(row)}
									</Fragment>
								))
							: visible.map(row)}
					</Sheet>
				</>
			)}
		</Section>
	)
}
