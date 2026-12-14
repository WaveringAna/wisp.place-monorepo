import type { Account } from '../accounts/types'
import { type AccountClients, ok } from '../api/clients'
import { listWebhookRecords } from '../engines/webhooks'
import { type Delivery, type Secret, toSecret, toWebhook, type Webhook } from '../model/webhooks'
import { useServices } from '../services'
import { type Across, useAcross } from './across'
import { keys } from './query'

export const webhooksQuery = (clients: AccountClients) => ({
	queryKey: keys.webhooks(clients.did),
	queryFn: async () => (await listWebhookRecords(clients)).map((record) => toWebhook(clients.did, record)),
})

export const deliveriesQuery = ({ did, wisp }: AccountClients) => ({
	queryKey: keys.deliveries(did),
	queryFn: async (): Promise<Delivery[]> => {
		const { deliveries } = await ok(wisp.get('place.wisp.v2.webhook.listDeliveries', { params: {} }))
		return deliveries.map((delivery) => ({ ...delivery, did }))
	},
	// Polling stops while wisp fails to answer; refresh or refocusing the window tries again.
	refetchInterval: (query: { state: { status: string } }) => (query.state.status === 'error' ? false : 60_000),
})

export const secretsQuery = ({ did, wisp }: AccountClients) => ({
	queryKey: keys.secrets(did),
	queryFn: async (): Promise<Secret[]> =>
		(await ok(wisp.get('place.wisp.v2.secret.list'))).secrets.map((meta) => toSecret(did, meta)),
})

/** Each account's webhooks, laid end to end in the order the accounts signed in. */
export function useWebhooks(accounts: readonly Account[]): Across<Webhook> {
	const { clients } = useServices()
	return useAcross(
		accounts,
		(account) => webhooksQuery(clients(account.did)),
		(rows: Webhook[]) => rows,
	)
}

/** Each account's recent deliveries, newest first within each account. */
export function useDeliveries(accounts: readonly Account[]): Across<Delivery> {
	const { clients } = useServices()
	return useAcross(
		accounts,
		(account) => deliveriesQuery(clients(account.did)),
		(rows: Delivery[]) => rows,
	)
}

export function useSecrets(accounts: readonly Account[]): Across<Secret> {
	const { clients } = useServices()
	return useAcross(
		accounts,
		(account) => secretsQuery(clients(account.did)),
		(rows: Secret[]) => rows,
	)
}
