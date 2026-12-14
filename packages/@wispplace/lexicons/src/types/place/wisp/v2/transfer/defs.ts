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
const id = 'place.wisp.v2.transfer.defs'

export interface DomainSubject {
  $type?: 'place.wisp.v2.transfer.defs#domainSubject'
  /** A wisp subdomain or custom domain the sender holds. */
  domain: string
}

const hashDomainSubject = 'domainSubject'

export function isDomainSubject<V>(v: V) {
  return is$typed(v, id, hashDomainSubject)
}

export function validateDomainSubject<V>(v: V) {
  return validate<DomainSubject & V>(v, id, hashDomainSubject)
}

export interface PrivateSiteSubject {
  $type?: 'place.wisp.v2.transfer.defs#privateSiteSubject'
  siteId: string
}

const hashPrivateSiteSubject = 'privateSiteSubject'

export function isPrivateSiteSubject<V>(v: V) {
  return is$typed(v, id, hashPrivateSiteSubject)
}

export function validatePrivateSiteSubject<V>(v: V) {
  return validate<PrivateSiteSubject & V>(v, id, hashPrivateSiteSubject)
}

/** An offer to hand a domain or private site to another account. */
export interface OfferView {
  $type?: 'place.wisp.v2.transfer.defs#offerView'
  subject: $Typed<DomainSubject> | $Typed<PrivateSiteSubject>
  sender: string
  recipient: string
  createdAt: string
  expiresAt: string
}

const hashOfferView = 'offerView'

export function isOfferView<V>(v: V) {
  return is$typed(v, id, hashOfferView)
}

export function validateOfferView<V>(v: V) {
  return validate<OfferView & V>(v, id, hashOfferView)
}
