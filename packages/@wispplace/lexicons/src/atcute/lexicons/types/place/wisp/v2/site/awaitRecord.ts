import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.site.awaitRecord",
	{
		"params": /*#__PURE__*/ v.object(
			{
				/**
				 * Revision from the previous response. Omit for an immediate snapshot.
				 * @minimum 0
				 */
				"after": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.integer()),
				/**
				 * Manifest CID returned by the PDS write.
				 */
				"cid": /*#__PURE__*/ v.cidString(),
				/**
				 * The caller's place.wisp.fs record URI, with a DID authority.
				 */
				"uri": /*#__PURE__*/ v.resourceUriString(),
			}
		),
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					/**
					 * Manifest CID returned by the PDS write.
					 */
					"cid": /*#__PURE__*/ v.cidString(),
					/**
					 * @minimum 0
					 */
					"filesCompleted": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.integer()),
					/**
					 * @minimum 0
					 */
					"filesTotal": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.integer()),
					/**
					 * @maxLength 32
					 */
					"pendingEdges": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
						/*#__PURE__*/ v.array(/*#__PURE__*/ v.constrain(
							/*#__PURE__*/ v.string(),
							[/*#__PURE__*/ v.stringLength(0, 32)]
						)),
						[/*#__PURE__*/ v.arrayLength(0, 32)]
					)),
					/**
					 * Stable reason for rejection, without upstream error text.
					 * @maxLength 64
					 */
					"reason": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.constrain(
						/*#__PURE__*/ v.string(),
						[/*#__PURE__*/ v.stringLength(0, 64)]
					)),
					/**
					 * Opaque change cursor for this URI and CID.
					 * @minimum 0
					 */
					"revision": /*#__PURE__*/ v.integer(),
					/**
					 * Only live confirms that all configured edges applied the update.
					 */
					"status": /*#__PURE__*/ v.string<"live" | "processing" | "propagating" | "rejected" | "superseded" | "waiting" | (string & {})>(),
					/**
					 * The caller's place.wisp.fs record URI, with a DID authority.
					 */
					"uri": /*#__PURE__*/ v.resourceUriString(),
				}
			),
		}
	}
);
type main$schematype = typeof _mainSchema;

export interface mainSchema extends main$schematype {}
export const mainSchema = _mainSchema as mainSchema;

export interface $params extends v.InferInput<mainSchema['params']> {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCQueries {
		"place.wisp.v2.site.awaitRecord": mainSchema;
	}
}
