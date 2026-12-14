import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _deliverySchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.webhook.listDeliveries#delivery")),
		/**
		 * CID of the record the event carried; absent for deletes.
		 */
		"cid": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.string()),
		"deliveredAt": /*#__PURE__*/ v.datetimeString(),
		"eventCollection": /*#__PURE__*/ v.nsidString(),
		"eventDid": /*#__PURE__*/ v.didString(),
		/**
		 * create, update or delete.
		 */
		"eventKind": /*#__PURE__*/ v.string(),
		"eventRkey": /*#__PURE__*/ v.string(),
		/**
		 * The place.wisp.v2.wh record that made the delivery.
		 */
		"rkey": /*#__PURE__*/ v.recordKeyString(),
		/**
		 * The delivery outcome as the webhook service recorded it.
		 */
		"status": /*#__PURE__*/ v.string(),
		/**
		 * Where the delivery was sent.
		 */
		"url": /*#__PURE__*/ v.string(),
	}
);
const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.webhook.listDeliveries",
	{
		"params": /*#__PURE__*/ v.object(
			{
				/**
				 * @minimum 1
				 * @maximum 100
				 * @default 100
				 */
				"limit": /*#__PURE__*/ v.optional(
					/*#__PURE__*/ v.constrain(
						/*#__PURE__*/ v.integer(),
						[/*#__PURE__*/ v.integerRange(1, 100)]
					),
					100
				),
			}
		),
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					get "deliveries"() {
						return /*#__PURE__*/ v.array(deliverySchema)
					},
				}
			),
		}
	}
);
type delivery$schematype = typeof _deliverySchema;
type main$schematype = typeof _mainSchema;

export interface deliverySchema extends delivery$schematype {}

export interface mainSchema extends main$schematype {}
export const deliverySchema = _deliverySchema as deliverySchema;
export const mainSchema = _mainSchema as mainSchema;

export interface Delivery extends v.InferInput<typeof deliverySchema> {}

export interface $params extends v.InferInput<mainSchema['params']> {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCQueries {
		"place.wisp.v2.webhook.listDeliveries": mainSchema;
	}
}
