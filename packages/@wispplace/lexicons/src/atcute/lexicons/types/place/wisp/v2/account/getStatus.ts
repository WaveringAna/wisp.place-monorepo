import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';

const _limitsSchema = /*#__PURE__*/ v.object(
	{
		"$type": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.literal("place.wisp.v2.account.getStatus#limits")),
		/**
		 * Largest single file, in bytes.
		 * @minimum 0
		 */
		"fileBytes": /*#__PURE__*/ v.integer(),
		/**
		 * Most files in one site.
		 * @minimum 0
		 */
		"fileCount": /*#__PURE__*/ v.integer(),
		/**
		 * Largest total size of one private site, in bytes.
		 * @minimum 0
		 */
		"privateSiteBytes": /*#__PURE__*/ v.integer(),
		/**
		 * Most files in one private site.
		 * @minimum 0
		 */
		"privateSiteFileCount": /*#__PURE__*/ v.integer(),
		/**
		 * Largest total size of one site, in bytes.
		 * @minimum 0
		 */
		"siteBytes": /*#__PURE__*/ v.integer(),
		/**
		 * Most wisp subdomains the account may hold. Absent when there is no limit.
		 * @minimum 0
		 */
		"wispSubdomains": /*#__PURE__*/ v.optional(/*#__PURE__*/ v.integer()),
	}
);
const _mainSchema = /*#__PURE__*/ v.query(
	"place.wisp.v2.account.getStatus",
	{
		"params": null,
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					"did": /*#__PURE__*/ v.didString(),
					get "limits"() {
						return limitsSchema
					},
					"supporter": /*#__PURE__*/ v.boolean(),
				}
			),
		}
	}
);
type limits$schematype = typeof _limitsSchema;
type main$schematype = typeof _mainSchema;

export interface limitsSchema extends limits$schematype {}

export interface mainSchema extends main$schematype {}
export const limitsSchema = _limitsSchema as limitsSchema;
export const mainSchema = _mainSchema as mainSchema;

export interface Limits extends v.InferInput<typeof limitsSchema> {}

export interface $params {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCQueries {
		"place.wisp.v2.account.getStatus": mainSchema;
	}
}
