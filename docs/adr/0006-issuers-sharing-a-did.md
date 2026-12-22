# ADR 0006: Issuer Connections Keyed by DID and Entity Identifier

## Status

Accepted. Amends [ADR 0001](0001-did-based-client-identification.md) and
[ADR 0005](0005-unverified-oid4vci-issuers.md): an issuer's connection is identified by its DID and its Entity
Identifier, not by its DID alone.
Amended by [ADR 0007](0007-verifiers-identified-by-entity-identifier.md): a Verifier with the `openid_federation:`
Client Identifier Prefix is keyed by its Entity Identifier alone.

## Context

ADR 0001 identifies every connection by a DID, and ADR 0005 stores an unverified issuer's connection under the DID that
signs its credentials. A multi-tenant agent can sign the credentials of all its tenants with one DID. Each tenant is a
Credential Issuer of its own, with its own Credential Issuer Identifier (OID4VCI 1.0, Section 12.2.4), its own name and
its own ecosystems. Keyed by the DID alone, all tenants fall into one connection: their credentials and history are
shown under whichever tenant was met last, with that tenant's ecosystems.

Verifiers carry no Entity Identifier: an OID4VP or SIOPv2 request names the verifier by its DID only.

## Decision

1. **Issuers.** An issuer's connection is the one with its DID and its Entity Identifier, the Credential Issuer
   Identifier. A connection with that DID and no Entity Identifier, stored before the Entity Identifier was recorded or
   created for a verifier, is taken over by the first issuer met under the DID, which sets its Entity Identifier. Any
   other issuer under the DID gets a new connection.
2. **Ids.** A new issuer connection's id is the hash of its name, URL, DID and Entity Identifier, as a JSON array. A
   connection created without one keeps the hash of its name, URL and DID. Stored connections keep their ids.
3. **Verifiers.** A verifier's interaction belongs to the most recently used connection with its DID. When that
   connection is an issuer's, it stays the issuer's: its name, URL, Entity Identifier and ecosystems are kept, and only
   the interaction time changes.
4. **"Previously connected"** is decided with the same key as the connection the interaction is recorded on.

## Consequences

Tenants of one agent are separate connections, each with its own credentials, history and ecosystems.

The persisted state does not change and needs no migration: `entity_id` is already stored, with a default for
connections stored without it.

A connection stored by UniMe `0.21.0` or earlier may hold the credentials of several tenants. It cannot be split: the
first tenant met after the update takes it over, and the credentials of the others stay on it. Their next offers get
connections of their own.

An issuer whose offers name its Credential Issuer Identifier in two spellings (with and without a trailing slash) gets
a connection for each, as the identifier is compared as a string.

Tenants that share a name and URL appear as two connections with the same name in the list.
