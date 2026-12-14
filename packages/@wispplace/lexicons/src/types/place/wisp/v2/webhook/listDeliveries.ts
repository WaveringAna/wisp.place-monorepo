/**
 * GENERATED CODE - DO NOT MODIFY
 */
import { type ValidationResult, BlobRef } from '@atproto/lexicon'
import { CID } from 'multiformats/cid'
import { validate as _validate } from '../../../../../lexicons.js'
import {
  type $Typed,
  is$typed as _is$typed,
  type OmitKey,
} from '../../../../../util.js'

const is$typed = _is$typed,
  validate = _validate
const id = 'place.wisp.v2.webhook.listDeliveries'

export type QueryParams = {
  limit: number
}
export type InputSchema = undefined

export interface OutputSchema {
  deliveries: Delivery[]
}

export type HandlerInput = void

export interface HandlerSuccess {
  encoding: 'application/json'
  body: OutputSchema
  headers?: { [key: string]: string }
}

export interface HandlerError {
  status: number
  message?: string
  error?: 'AuthenticationRequired'
}

export type HandlerOutput = HandlerError | HandlerSuccess

export interface Delivery {
  $type?: 'place.wisp.v2.webhook.listDeliveries#delivery'
  /** The place.wisp.v2.wh record that made the delivery. */
  rkey: string
  /** Where the delivery was sent. */
  url: string
  /** create, update or delete. */
  eventKind: string
  eventDid: string
  eventCollection: string
  eventRkey: string
  /** CID of the record the event carried; absent for deletes. */
  cid?: string
  /** The delivery outcome as the webhook service recorded it. */
  status: string
  deliveredAt: string
}

const hashDelivery = 'delivery'

export function isDelivery<V>(v: V) {
  return is$typed(v, id, hashDelivery)
}

export function validateDelivery<V>(v: V) {
  return validate<Delivery & V>(v, id, hashDelivery)
}
