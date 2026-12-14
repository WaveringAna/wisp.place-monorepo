import type {} from '@atcute/lexicons';
import * as v from '@atcute/lexicons/validations';
import type {} from '@atcute/lexicons/ambient';
import * as PlaceWispV2TransferDefs from "./defs.js";

const _mainSchema = /*#__PURE__*/ v.procedure(
	"place.wisp.v2.transfer.cancel",
	{
		"params": null,
		"input": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					get "subject"() {
						return /*#__PURE__*/ v.variant(
							[
								PlaceWispV2TransferDefs.domainSubjectSchema,
								PlaceWispV2TransferDefs.privateSiteSubjectSchema
							],
							true
						)
					},
				}
			),
		},
		"output": {
			"type": "lex",
			"schema": /*#__PURE__*/ v.object(
				{
					"cancelled": /*#__PURE__*/ v.literal(true),
					get "subject"() {
						return /*#__PURE__*/ v.variant(
							[
								PlaceWispV2TransferDefs.domainSubjectSchema,
								PlaceWispV2TransferDefs.privateSiteSubjectSchema
							],
							true
						)
					},
				}
			),
		}
	}
);
type main$schematype = typeof _mainSchema;

export interface mainSchema extends main$schematype {}
export const mainSchema = _mainSchema as mainSchema;

export interface $params {}

export interface $input extends v.InferXRPCBodyInput<mainSchema['input']> {}

export interface $output extends v.InferXRPCBodyInput<mainSchema['output']> {}
declare module '@atcute/lexicons/ambient' {
	interface XRPCProcedures {
		"place.wisp.v2.transfer.cancel": mainSchema;
	}
}
