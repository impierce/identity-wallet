pub mod actions;
pub mod reducers;

use crate::error::AppError;
use crate::state::{
    did::{
        validate_domain_linkage::ValidationStatus,
        validate_linked_verifiable_presentations::LinkedVerifiableCredentialData,
    },
    qr_code::reducers::accept_connection::EcosystemsUnavailable,
    user_prompt::{ClientMetadata, EcosystemProfile},
};

use super::{
    core_utils::{DateUtils, PendingConnectionData},
    FeatTrait,
};

use crate::identity::{ConnectionKey, Proof, ProofMethod};
use log::info;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use ts_rs::TS;

#[derive(Default, Serialize, Deserialize, Clone, Debug, TS, PartialEq)]
#[ts(export, export_to = "bindings/connections/Connections.ts")]
pub struct Connections(pub Vec<Connection>);

impl Connections {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// The index of the connection to the party with `key`, `entity_id` and `proofs`: among the connections with the
    /// same key, or else among those with an identity of the same proofs (such as a connection still keyed by the DID
    /// it was stored under before `AppState` version 2), the one [`Self::of_entity`] picks.
    ///
    /// The DID that signs the credentials of an unverified issuer (`credential_signature`) is bound to the issuer's DNS
    /// name, so it finds no connection under another key: two unverified issuers that sign with the same DID stay two
    /// connections. It only finds a connection stored before `AppState` version 2, which recorded that DID.
    pub fn position(&self, key: &ConnectionKey, entity_id: Option<&str>, proofs: &[Proof]) -> Option<usize> {
        let same_key = self
            .0
            .iter()
            .enumerate()
            .filter(|(_, connection)| &connection.key == key);
        let same_identity = self.0.iter().enumerate().filter(|(_, connection)| {
            connection.proofs.iter().any(|stored| {
                proofs
                    .iter()
                    .any(|proof| proof.identity == stored.identity && Self::may_match(stored, proof))
            })
        });
        Self::of_entity(same_key, entity_id).or_else(|| Self::of_entity(same_identity, entity_id))
    }

    /// The connection among `candidates` an interaction with the Entity Identifier `entity_id` belongs to (ADR 0006):
    /// the tenants of a multi-tenant agent share a DNS name and may sign with one DID, and each is a connection of its
    /// own.
    ///
    /// - With an Entity Identifier: the connection with that Entity Identifier, else one without (stored before it was
    ///   recorded, or met as a verifier), which the issuer then takes over.
    /// - Without one (a verifier identified by a DID, a SIOPv2 relying party): the most recently used connection.
    fn of_entity<'a>(
        candidates: impl Iterator<Item = (usize, &'a Connection)>,
        entity_id: Option<&str>,
    ) -> Option<usize> {
        let candidates: Vec<_> = candidates.collect();
        match entity_id {
            Some(entity_id) => candidates
                .iter()
                .find(|(_, connection)| connection.entity_id.as_deref() == Some(entity_id))
                .or_else(|| candidates.iter().find(|(_, connection)| connection.entity_id.is_none()))
                .map(|(index, _)| *index),
            None => candidates
                .into_iter()
                .reduce(|latest, candidate| match used_later(candidate.1, latest.1) {
                    true => candidate,
                    false => latest,
                })
                .map(|(index, _)| index),
        }
    }

    /// Whether `proof` may find a connection with `stored` under another key, see [`Connections::position`].
    fn may_match(stored: &Proof, proof: &Proof) -> bool {
        match (&stored.method, &proof.method) {
            (ProofMethod::CredentialSignature, _) => false,
            (ProofMethod::Migrated, _) => true,
            (_, ProofMethod::CredentialSignature) => false,
            _ => true,
        }
    }

    /// The index of the connection to the party of `client_metadata`, see [`Connections::position`].
    pub fn position_of(&self, client_metadata: &ClientMetadata) -> Option<usize> {
        let key = client_metadata.connection_key()?;
        self.position(&key, client_metadata.entity_id.as_deref(), &client_metadata.proofs)
    }

    /// The connection to the party of `client_metadata`, see [`Connections::position`].
    pub fn find(&self, client_metadata: &ClientMetadata) -> Option<&Connection> {
        self.position_of(client_metadata).map(|index| &self.0[index])
    }

    /// Inserts a new connection into the list of connections if it does not already exist. If it does exist, refreshes
    /// its display data with what was just fetched, updates the last interaction time and returns a reference to the
    /// connection.
    ///
    /// A connection has at least one proof, so a counterparty without one (an unverified OID4VCI issuer before its
    /// credential was verified, see ADR 0005) cannot become a connection. The connection's key and display data are
    /// replaced by the ones just verified, unless it stays an issuer's ([`Connection::stays_issuers`]); its proofs are
    /// merged with them ([`merge_proofs`]).
    pub fn update_last_interaction_or_insert_new(
        &mut self,
        pending_connection_data: &PendingConnectionData,
    ) -> Result<&mut Connection, AppError> {
        let client_metadata = &pending_connection_data.client_metadata;
        let url = &client_metadata.connection_url;
        let name = &client_metadata.client_name;
        let proofs = &client_metadata.proofs;
        let key = match (client_metadata.connection_key(), proofs.is_empty()) {
            (Some(key), false) => key,
            _ => {
                return Err(AppError::UntrustedError(format!(
                    "The identity of {url} is not verified, so it cannot be a connection"
                )))
            }
        };

        // We use indexing here to avoid ending up with the Option return of get/get_mut even though push never fails, in turn avoiding error handling on something that actually cannot fail.
        let connection_index = if let Some(index) = self.position(&key, client_metadata.entity_id.as_deref(), proofs) {
            info!("Updating existing connection: {name}, {url}, {key}");
            let connection = &mut self.0[index];
            // A verifier with the DID of an issuer knows no Entity Identifier, and its ecosystems were looked up at its
            // URL: the connection stays the issuer's, with its key, proofs, Entity Identifier, display data and the
            // ecosystems found at it. With issuers sharing the DID, the verifier would otherwise rename whichever was
            // used last.
            if !connection.stays_issuers(client_metadata) {
                // The `id` is kept even if the name or url changed, since history events and credentials refer to it.
                connection.name = name.to_string();
                connection.url = url.to_string();
                connection.key = key;
                connection.proofs = merge_proofs(&connection.proofs, proofs);
                connection.domain_validation = pending_connection_data.domain_validation.clone();
                connection.linked_verifiable_presentations =
                    pending_connection_data.linked_verifiable_presentations.clone();
                connection.entity_id = client_metadata.entity_id.clone();
                connection.update_ecosystems(
                    pending_connection_data.ecosystems.clone(),
                    pending_connection_data.ecosystems_check.clone(),
                );
            } else if connection.key == key {
                // A verifier under the issuer's DNS name, such as an `x509_san_dns:` one, is the same party. One found
                // by a DID that issuers may share is not added to whichever of them was used last.
                connection.proofs = merge_proofs(&connection.proofs, proofs);
            }
            connection.update_last_interaction_time();
            index
        } else {
            info!("Inserting new connection: {name}, {url}, {key}");
            let mut connection = Connection::new(
                name.to_string(),
                url.to_string(),
                key,
                proofs.clone(),
                pending_connection_data.domain_validation.clone(),
                pending_connection_data.linked_verifiable_presentations.clone(),
                pending_connection_data.ecosystems.clone(),
            );
            connection.ecosystems_check = pending_connection_data.ecosystems_check.clone();
            if let Some(entity_id) = &client_metadata.entity_id {
                connection.set_entity_id_of_new(entity_id);
            }
            self.0.push(connection);
            self.0.len() - 1
        };

        Ok(&mut self.0[connection_index])
    }
}

/// The proofs of a connection with `stored` once the party is verified with `verified`: the proofs just verified replace
/// the stored ones of the same role, issuer or verifier ([`ProofMethod::is_verifiers`]), and the stored ones of the other
/// role stay. A party that issues and verifies under one DNS name keeps one connection with both (ADR 0004). Within a
/// role the latest verification counts, so a party that changed its DID is not held to the old one. A `migrated` proof
/// is of no known role and is replaced by any verification.
pub fn merge_proofs(stored: &[Proof], verified: &[Proof]) -> Vec<Proof> {
    let replaced = |proof: &Proof| {
        proof.method == ProofMethod::Migrated
            || verified
                .iter()
                .any(|new| new.method.is_verifiers() == proof.method.is_verifiers())
    };
    let mut merged: Vec<Proof> = stored
        .iter()
        .filter(|proof| !replaced(proof))
        .chain(verified)
        .cloned()
        .collect();
    // The issuer's proofs first, as an issuer's connection lists them.
    merged.sort_by_key(|proof| proof.method.is_verifiers());
    merged.dedup();
    merged
}

#[typetag::serde(name = "connections")]
impl FeatTrait for Connections {}

/// Connection represents a connection to either a `Client` or an `Issuer`. In the OpenID 4 Verifiable Credentials
/// (OID4VC) context, a `Client` is often referred to as a `Relying Party` and an `Issuer` is often referred to as a
/// `Credential Issuer`.
/// More information can be found here:
/// - [Relying Party](https://github.com/impierce/openid4vc/tree/dev/siopv2)
/// - [Credential Issuer](https://github.com/impierce/openid4vc/tree/dev/oid4vci)
#[derive(Clone, Serialize, Debug, Deserialize, TS, Default)]
#[ts(export, export_to = "bindings/connections/Connection.ts")]
#[serde(default)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub url: String,
    /// What the connection is found by: the party's Entity Identifier or DNS name, or its DID when only that is
    /// verified (ADR 0004).
    pub key: ConnectionKey,
    /// The identities of the party the wallet has verified, and how (ADR 0004). Stored as `did` before `AppState`
    /// version 2.
    pub proofs: Vec<Proof>,
    // TODO: is this needed?
    pub verified: bool,
    pub first_interacted: String,
    pub last_interacted: String,
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linked_verifiable_presentations: Option<Vec<LinkedVerifiableCredentialData>>,
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ecosystems: Option<Vec<EcosystemProfile>>,
    /// The outcome of the last attempt to resolve `ecosystems`. Absent for connections stored before it was recorded.
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ecosystems_check: Option<EcosystemsCheck>,
    /// The OpenID Federation Entity Identifier `ecosystems` are resolved from (`ClientMetadata::entity_id`). Absent
    /// for verifiers identified by a DID, and for issuers stored before it was recorded: `url` is used instead. Tells
    /// apart connections with the same `key` ([`Connections::position`], ADR 0006), and part of the id of a
    /// connection created with it.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_validation: Option<(ValidationStatus, String)>, // The String represents the last_validated timestamp
    /// The ids of the credentials last shared with this connection, keyed by the requested credential types.
    #[ts(skip)]
    #[serde(skip_serializing_if = "HashMap::is_empty")]
    pub last_shared_credentials: HashMap<String, Vec<String>>,
}

/// Whether `candidate` was used after `latest`, by `last_interacted`. A time that does not parse counts as earlier.
fn used_later(candidate: &Connection, latest: &Connection) -> bool {
    let time = |connection: &Connection| chrono::DateTime::parse_from_rfc3339(&connection.last_interacted).ok();
    time(candidate) > time(latest)
}

impl Connection {
    /// Sets the Entity Identifier of a connection just created, and makes it part of its id: the tenants of one agent
    /// can share a DID, a name and a URL (the host), and must not share an id.
    fn set_entity_id_of_new(&mut self, entity_id: &str) {
        self.id = sha256::digest(serde_json::json!([self.name, self.url, self.key.to_string(), entity_id]).to_string())
            .to_string();
        self.entity_id = Some(entity_id.to_string());
    }

    pub fn new(
        name: String,
        url: String,
        key: ConnectionKey,
        proofs: Vec<Proof>,
        domain_validation: Option<(ValidationStatus, String)>,
        linked_verifiable_presentations: Option<Vec<LinkedVerifiableCredentialData>>,
        ecosystems: Option<Vec<EcosystemProfile>>,
    ) -> Self {
        // TODO(ngdil): Temporary solution to support NGDIL demo, replace with different unique identifier to distinguish connection
        // The key is part of the hash (and an issuer's Entity Identifier, added by `set_entity_id_of_new`): two
        // connections with the same name and URL but different keys (verifiers with different DIDs) must not share an
        // id. The fields are hashed as a JSON array, so that no two tuples give the same bytes. Stored connections keep
        // their ids.
        let id = sha256::digest(serde_json::json!([name, url, key.to_string()]).to_string()).to_string();
        let current_datetime = DateUtils::new_date_string();
        Self {
            id,
            name,
            url,
            key,
            proofs,
            verified: false,
            first_interacted: current_datetime.clone(),
            last_interacted: current_datetime,
            linked_verifiable_presentations,
            ecosystems,
            ecosystems_check: None,
            entity_id: None,
            domain_validation,
            last_shared_credentials: HashMap::new(),
        }
    }

    /// Whether the connection stays an issuer's when a counterparty with `client_metadata` interacts under its DID: a
    /// verifier knows no Entity Identifier, so it changes neither the issuer's display data nor its logo.
    pub fn stays_issuers(&self, client_metadata: &ClientMetadata) -> bool {
        client_metadata.entity_id.is_none() && self.entity_id.is_some()
    }

    pub fn update_last_interaction_time(&mut self) {
        self.last_interacted = DateUtils::new_date_string();
    }

    /// Records a new attempt to resolve the connection's ecosystems. A failed attempt keeps the ecosystems found
    /// before, so they stay on display, marked as unconfirmed by `ecosystems_check`.
    pub fn update_ecosystems(&mut self, ecosystems: Option<Vec<EcosystemProfile>>, check: Option<EcosystemsCheck>) {
        let Some(check) = check else {
            self.ecosystems = ecosystems;
            return;
        };

        if check.resolved {
            self.ecosystems = ecosystems;
        }

        let last_resolved = check
            .last_resolved
            .clone()
            .or_else(|| self.ecosystems_check.as_ref()?.last_resolved.clone());
        self.ecosystems_check = Some(EcosystemsCheck { last_resolved, ..check });
    }
}

/// The outcome of the last attempt to resolve a connection's ecosystems.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, TS)]
#[ts(export, export_to = "bindings/connections/EcosystemsCheck.ts")]
pub struct EcosystemsCheck {
    /// Whether the attempt determined the ecosystems, including that there are none. When it did not, the connection
    /// keeps the ecosystems of the last attempt that did.
    pub resolved: bool,
    /// When the last attempt ran (RFC 3339).
    pub last_checked: String,
    /// When an attempt last determined the ecosystems (RFC 3339).
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_resolved: Option<String>,
}

impl EcosystemsCheck {
    /// Splits a discovery result into the ecosystems to show, `None` for none, and the check that produced them.
    pub fn outcome(
        result: Result<Vec<EcosystemProfile>, EcosystemsUnavailable>,
    ) -> (Option<Vec<EcosystemProfile>>, EcosystemsCheck) {
        let now = DateUtils::new_date_string();
        match result {
            Ok(ecosystems) => (
                Some(ecosystems).filter(|ecosystems| !ecosystems.is_empty()),
                EcosystemsCheck {
                    resolved: true,
                    last_checked: now.clone(),
                    last_resolved: Some(now),
                },
            ),
            Err(e) => {
                log::warn!("Failed to resolve ecosystems: {e}");
                (
                    None,
                    EcosystemsCheck {
                        resolved: false,
                        last_checked: now,
                        last_resolved: None,
                    },
                )
            }
        }
    }
}

/// Implement PartialEq for Connection to allow for comparison of Connection instances for testing purposes.
/// TODO(test): This implementation should be behind a "test" feature flag.
impl PartialEq for Connection {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.name == other.name && self.url == other.url && self.verified == other.verified
    }
}

#[cfg(test)]
mod tests {
    use crate::state::core_utils::PendingConnectionData;
    use crate::state::user_prompt::ClientMetadata;

    use super::*;
    use crate::identity::{Identity, ProofMethod};

    /// A verifier whose signed request verified `identity`.
    fn pending_connection_data(url: &str, name: &str, identity: Identity) -> PendingConnectionData {
        pending_connection_data_with(url, name, vec![Proof::new(identity, ProofMethod::SignedRequest)])
    }

    fn pending_connection_data_with(url: &str, name: &str, proofs: Vec<Proof>) -> PendingConnectionData {
        PendingConnectionData {
            client_metadata: ClientMetadata {
                client_name: name.to_string(),
                logo_uri: None,
                connection_url: url.to_string(),
                redirect_uri: None,
                proofs,
                entity_id: None,
            },
            domain_validation: None,
            linked_verifiable_presentations: None,
            ecosystems: None,
            ecosystems_check: None,
        }
    }

    fn contains(connections: &Connections, identity: &Identity) -> bool {
        connections
            .0
            .iter()
            .any(|connection| connection.proofs.iter().any(|proof| &proof.identity == identity))
    }

    /// An issuer verified with the DID document `did` serves at its DNS name, with the Entity Identifier `entity_id`.
    fn issuer(url: &str, name: &str, did: &str, entity_id: Option<&str>) -> PendingConnectionData {
        let mut issuer = pending_connection_data_with(
            url,
            name,
            vec![Proof::new(
                Identity::did(did).unwrap(),
                ProofMethod::WellKnownDidDocument,
            )],
        );
        issuer.client_metadata.entity_id = entity_id.map(str::to_string);
        issuer
    }

    #[test]
    fn an_issuer_entity_id_is_kept_when_the_same_did_verifies() {
        let mut connections = Connections::new();
        let did = "did:web:agent.example";
        let mut issuer = issuer(
            "https://agent.example",
            "Issuer",
            did,
            Some("https://agent.example/tenants/a"),
        );
        issuer.ecosystems = Some(vec![]);

        connections.update_last_interaction_or_insert_new(&issuer).unwrap();
        assert_eq!(
            connections.0[0].entity_id.as_deref(),
            Some("https://agent.example/tenants/a")
        );

        // As a verifier, the same DID comes with no Entity Identifier, and ecosystems looked up at its URL.
        connections
            .update_last_interaction_or_insert_new(&pending_connection_data(
                "https://agent.example",
                "Issuer",
                Identity::did(did).unwrap(),
            ))
            .unwrap();
        assert_eq!(connections.0.len(), 1);
        assert_eq!(
            connections.0[0].entity_id.as_deref(),
            Some("https://agent.example/tenants/a")
        );
        assert_eq!(connections.0[0].ecosystems, Some(vec![]));
        // The key and proofs stay the issuer's too.
        assert_eq!(connections.0[0].key, ConnectionKey::Domain("agent.example".to_string()));
        assert_eq!(connections.0[0].proofs, issuer.client_metadata.proofs);
    }

    fn tenant(name: &str, entity_id: Option<&str>) -> PendingConnectionData {
        issuer("https://agent.example", name, "did:web:agent.example", entity_id)
    }

    /// A verifier signing its requests with `did`.
    fn verifier(did: &str) -> PendingConnectionData {
        pending_connection_data("https://agent.example", "Verifier", Identity::did(did).unwrap())
    }

    fn verifier_position(connections: &Connections, did: &str) -> Option<usize> {
        connections.position_of(&verifier(did).client_metadata)
    }

    #[test]
    fn issuers_sharing_a_did_are_connections_of_their_own() {
        let mut connections = Connections::new();
        let mut tenant_a = tenant("Tenant", Some("https://agent.example/tenants/a"));
        tenant_a.ecosystems = Some(vec![ecosystem("A")]);
        let mut tenant_b = tenant("Tenant", Some("https://agent.example/tenants/b"));
        tenant_b.ecosystems = Some(vec![ecosystem("B")]);

        let a = connections
            .update_last_interaction_or_insert_new(&tenant_a)
            .unwrap()
            .clone();
        let b = connections
            .update_last_interaction_or_insert_new(&tenant_b)
            .unwrap()
            .clone();

        assert_eq!(connections.0.len(), 2);
        // Same name, URL (the host) and DID: the Entity Identifier keeps the ids apart.
        assert_ne!(a.id, b.id);
        assert_eq!(
            connections.0[0].entity_id.as_deref(),
            Some("https://agent.example/tenants/a")
        );
        assert_eq!(connections.0[0].ecosystems, Some(vec![ecosystem("A")]));
        assert_eq!(
            connections.0[1].entity_id.as_deref(),
            Some("https://agent.example/tenants/b")
        );

        // Tenant A again: its own connection, tenant B's untouched.
        let mut renamed_a = tenant("Tenant A", Some("https://agent.example/tenants/a"));
        renamed_a.ecosystems = Some(vec![]);
        let again = connections
            .update_last_interaction_or_insert_new(&renamed_a)
            .unwrap()
            .clone();
        assert_eq!(again.id, a.id);
        assert_eq!(connections.0.len(), 2);
        assert_eq!(connections.0[0].name, "Tenant A");
        assert_eq!(connections.0[1].name, "Tenant");
        assert_eq!(connections.0[1].ecosystems, Some(vec![ecosystem("B")]));
        assert_eq!(
            connections
                .find(&tenant("B", Some("https://agent.example/tenants/b")).client_metadata)
                .map(|connection| &connection.id),
            Some(&b.id)
        );
    }

    #[test]
    fn a_connection_without_entity_id_is_taken_over_by_the_first_issuer_under_its_did() {
        let mut connections = Connections::new();
        // Stored before the Entity Identifier was recorded.
        let stored = connections
            .update_last_interaction_or_insert_new(&tenant("Tenant", None))
            .unwrap()
            .clone();

        let taken_over = connections
            .update_last_interaction_or_insert_new(&tenant("Tenant", Some("https://agent.example/tenants/a")))
            .unwrap()
            .clone();
        assert_eq!(taken_over.id, stored.id);
        assert_eq!(taken_over.entity_id.as_deref(), Some("https://agent.example/tenants/a"));

        connections
            .update_last_interaction_or_insert_new(&tenant("Tenant", Some("https://agent.example/tenants/b")))
            .unwrap();
        assert_eq!(connections.0.len(), 2);
        assert_ne!(connections.0[1].id, stored.id);
    }

    #[test]
    fn a_verifier_sharing_the_did_of_issuers_is_their_most_recently_used_connection() {
        let mut connections = Connections::new();
        connections
            .update_last_interaction_or_insert_new(&tenant("A", Some("https://agent.example/tenants/a")))
            .unwrap();
        connections
            .update_last_interaction_or_insert_new(&tenant("B", Some("https://agent.example/tenants/b")))
            .unwrap();
        connections.0[0].last_interacted = "2026-01-02T00:00:00+00:00".to_string();
        connections.0[1].last_interacted = "2026-01-01T00:00:00.5+00:00".to_string();

        assert_eq!(verifier_position(&connections, "did:web:agent.example"), Some(0));
        let connection = connections
            .update_last_interaction_or_insert_new(&verifier("did:web:agent.example"))
            .unwrap()
            .clone();
        assert_eq!(connections.0.len(), 2);
        assert_eq!(connection.id, connections.0[0].id);
        // The connection stays the issuer's, as for a single issuer: its Entity Identifier, its name and its key.
        assert_eq!(connection.entity_id.as_deref(), Some("https://agent.example/tenants/a"));
        assert_eq!(connection.name, "A");
        assert_eq!(connection.key, ConnectionKey::Domain("agent.example".to_string()));
        assert_ne!(connection.last_interacted, "2026-01-02T00:00:00+00:00");
        assert!(connection.stays_issuers(&verifier("did:web:agent.example").client_metadata));
        assert!(!connection.stays_issuers(&tenant("A", Some("https://agent.example/tenants/a")).client_metadata));
        assert_eq!(connections.0[1].name, "B");

        // Fractions of seconds and other offsets compare as times, not as text.
        connections.0[0].last_interacted = "2026-01-01T00:00:00+00:00".to_string();
        connections.0[1].last_interacted = "2026-01-01T01:00:00.5+02:00".to_string();
        assert_eq!(verifier_position(&connections, "did:web:agent.example"), Some(0));
        connections.0[1].last_interacted = "2026-01-01T00:00:00.5+00:00".to_string();
        assert_eq!(verifier_position(&connections, "did:web:agent.example"), Some(1));
        assert_eq!(verifier_position(&connections, "did:web:other.example"), None);

        // On a tie the first wins; a time that does not parse counts as earlier.
        connections.0[1].last_interacted = connections.0[0].last_interacted.clone();
        assert_eq!(verifier_position(&connections, "did:web:agent.example"), Some(0));
        connections.0[0].last_interacted = "not a time".to_string();
        assert_eq!(verifier_position(&connections, "did:web:agent.example"), Some(1));
    }

    #[test]
    fn test_update_or_insert() {
        let mut connections = Connections::new();
        let url = "https://example.com";
        let name = "Example";
        let did = Identity::did("did:example:123").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 1);
        assert!(contains(&connections, &did));

        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        // The last interaction time should have been updated.
        assert_ne!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn test_update_or_insert_refreshes_display_data_of_existing_connection() {
        let mut connections = Connections::new();
        let did = Identity::did("did:example:123").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(
                "https://example.com",
                "Old name",
                did.clone(),
            ))
            .unwrap()
            .clone();

        let mut refreshed = pending_connection_data("https://new.example.com", "New name", did.clone());
        refreshed.domain_validation = Some((ValidationStatus::Success, DateUtils::new_date_string()));
        let updated = connections.update_last_interaction_or_insert_new(&refreshed).unwrap();

        assert_eq!(updated.id, connection.id);
        assert_eq!(updated.first_interacted, connection.first_interacted);
        assert_eq!(updated.name, "New name");
        assert_eq!(updated.url, "https://new.example.com");
        assert!(matches!(
            updated.domain_validation,
            Some((ValidationStatus::Success, _))
        ));
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn test_update_or_insert_distinguishes_connections_by_did() {
        let mut connections = Connections::new();
        let did = Identity::did("did:example:123").unwrap();
        let url = "https://example.com";
        let name = "Example";
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 1);
        assert!(contains(&connections, &did));

        // A different DID is a different connection, even when the display name and url is identical.
        let other_did = Identity::did("did:example:456").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, other_did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 2);
        assert!(contains(&connections, &did));
        assert!(contains(&connections, &other_did));
        // Each has its own id, so the credentials and history events of one are not attributed to the other.
        assert_ne!(connections.0[0].id, connections.0[1].id);
    }

    #[test]
    fn connection_ids_keep_the_fields_apart() {
        // Joined, both give `Example` + `https://issuer.test/did:web:a:` + `did:web:b`.
        let connection = |url: &str, did: &str| {
            Connection::new(
                "Example".to_string(),
                url.to_string(),
                ConnectionKey::Did(did.to_string()),
                vec![],
                None,
                None,
                None,
            )
        };

        assert_ne!(
            connection("https://issuer.test/", "did:web:a:did:web:b").id,
            connection("https://issuer.test/did:web:a:", "did:web:b").id
        );
    }

    #[test]
    fn a_counterparty_without_an_identity_does_not_become_a_connection() {
        let mut connections = Connections::new();
        let mut unverified = pending_connection_data(
            "https://example.com",
            "Example",
            Identity::did("did:example:123").unwrap(),
        );
        unverified.client_metadata.proofs = vec![];

        assert!(connections.update_last_interaction_or_insert_new(&unverified).is_err());
        assert!(connections.0.is_empty());
    }

    #[test]
    fn an_issuer_is_one_connection_whatever_proves_its_identity() {
        let mut connections = Connections::new();
        let url = "https://issuer.example";
        let did_web = Identity::did("did:web:issuer.example").unwrap();
        let x509 = Identity::X509 {
            dns_name: "issuer.example".to_string(),
        };

        let first = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                url,
                "Issuer",
                vec![Proof::new(did_web, ProofMethod::WellKnownDidDocument)],
            ))
            .unwrap()
            .clone();
        assert_eq!(first.key, ConnectionKey::Domain("issuer.example".to_string()));

        // The issuer moves from its DID document to a certificate for the same DNS name.
        let proofs = vec![Proof::new(x509, ProofMethod::SignedMetadata)];
        let updated = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(url, "Issuer", proofs.clone()))
            .unwrap();

        assert_eq!(updated.id, first.id);
        assert_eq!(updated.proofs, proofs);
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn a_party_that_verifies_and_issues_under_one_dns_name_is_one_connection_with_both_proofs() {
        let x509 = Identity::X509 {
            dns_name: "bank.example".to_string(),
        };
        let as_verifier = Proof::new(x509.clone(), ProofMethod::SignedRequest);
        let as_issuer = Proof::new(x509, ProofMethod::CredentialCertificate);
        let did = Identity::did("did:web:bank.example").unwrap();

        // First met as an `x509_san_dns:` verifier, then as an issuer verified by its credentials' certificate.
        let mut connections = Connections::new();
        let first = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://bank.example",
                "Bank",
                vec![as_verifier.clone()],
            ))
            .unwrap()
            .clone();
        let mut issuer = pending_connection_data_with("https://bank.example", "Bank", vec![as_issuer.clone()]);
        issuer.client_metadata.entity_id = Some("https://bank.example/".to_string());
        let updated = connections
            .update_last_interaction_or_insert_new(&issuer)
            .unwrap()
            .clone();
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.proofs, vec![as_issuer.clone(), as_verifier.clone()]);

        // The verifier again: the connection stays the issuer's, and keeps both proofs.
        let updated = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://bank.example",
                "Verifier name",
                vec![as_verifier.clone()],
            ))
            .unwrap()
            .clone();
        assert_eq!(updated.name, "Bank");
        assert_eq!(updated.proofs, vec![as_issuer, as_verifier.clone()]);

        // The issuer moves to a DID document: its own proof is replaced, the verifier's stays.
        let moved = connections
            .update_last_interaction_or_insert_new(&issuer_with(
                &issuer,
                Proof::new(did.clone(), ProofMethod::WellKnownDidDocument),
            ))
            .unwrap()
            .clone();
        assert_eq!(
            moved.proofs,
            vec![Proof::new(did, ProofMethod::WellKnownDidDocument), as_verifier]
        );
        assert_eq!(connections.0.len(), 1);
    }

    fn issuer_with(issuer: &PendingConnectionData, proof: Proof) -> PendingConnectionData {
        let mut issuer = issuer.clone();
        issuer.client_metadata.proofs = vec![proof];
        issuer
    }

    #[test]
    fn a_migrated_proof_is_replaced_by_any_verification() {
        let did = Identity::did("did:web:bank.example").unwrap();
        let migrated = Proof::new(did.clone(), ProofMethod::Migrated);
        let signed_request = Proof::new(did, ProofMethod::SignedRequest);
        assert_eq!(
            merge_proofs(&[migrated], std::slice::from_ref(&signed_request)),
            vec![signed_request]
        );
    }

    #[test]
    fn a_connection_stored_under_its_did_is_found_and_rekeyed_by_its_dns_name() {
        let did_web = Identity::did("did:web:issuer.example").unwrap();
        let mut connections = Connections(vec![Connection::new(
            "Issuer".to_string(),
            "https://issuer.example".to_string(),
            ConnectionKey::Did("did:web:issuer.example".to_string()),
            vec![Proof::new(did_web.clone(), ProofMethod::Migrated)],
            None,
            None,
            None,
        )]);
        let id = connections.0[0].id.clone();

        let updated = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://issuer.example",
                "Issuer",
                vec![Proof::new(did_web, ProofMethod::WellKnownDidDocument)],
            ))
            .unwrap();

        assert_eq!(updated.id, id);
        assert_eq!(updated.key, ConnectionKey::Domain("issuer.example".to_string()));
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn unverified_issuers_signing_with_the_same_did_stay_two_connections() {
        let did = Identity::did("did:key:z6MkhaXgBZDvotDkL5257faiztiGiC2QtKLGpbnnEGta2doK").unwrap();
        let signed_by_did = || vec![Proof::new(did.clone(), ProofMethod::CredentialSignature)];
        let mut connections = Connections::new();

        let first = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://a.example",
                "A",
                signed_by_did(),
            ))
            .unwrap()
            .clone();
        let second = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://b.example",
                "B",
                signed_by_did(),
            ))
            .unwrap()
            .clone();

        assert_ne!(second.id, first.id);
        assert_eq!(connections.0.len(), 2);
        assert_eq!(connections.0[0].key, ConnectionKey::Domain("a.example".to_string()));
        assert_eq!(connections.0[0].url, "https://a.example");
    }

    #[test]
    fn an_unverified_issuer_finds_its_connection_stored_under_its_did() {
        let did = Identity::did("did:key:z6MkhaXgBZDvotDkL5257faiztiGiC2QtKLGpbnnEGta2doK").unwrap();
        let mut connections = Connections(vec![Connection::new(
            "Issuer".to_string(),
            "https://issuer.example".to_string(),
            ConnectionKey::Did(did.to_string()),
            vec![Proof::new(did.clone(), ProofMethod::Migrated)],
            None,
            None,
            None,
        )]);
        let id = connections.0[0].id.clone();

        let updated = connections
            .update_last_interaction_or_insert_new(&pending_connection_data_with(
                "https://issuer.example",
                "Issuer",
                vec![Proof::new(did, ProofMethod::CredentialSignature)],
            ))
            .unwrap();

        assert_eq!(updated.id, id);
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn the_id_of_a_connection_with_a_did_is_as_before() {
        let connection = Connection::new(
            "Example".to_string(),
            "https://example.com".to_string(),
            ConnectionKey::Did("did:example:123".to_string()),
            vec![],
            None,
            None,
            None,
        );

        let id = sha256::digest(serde_json::json!(["Example", "https://example.com", "did:example:123"]).to_string());
        assert_eq!(connection.id, id);
    }

    /// A verifier identified by its Entity Identifier, verified with its Entity Configuration (ADR 0007).
    fn federation_verifier(entity_id: &str) -> PendingConnectionData {
        let mut verifier = pending_connection_data_with(
            "https://verifier.example",
            "Verifier",
            vec![Proof::new(
                Identity::EntityId(entity_id.to_string()),
                ProofMethod::EntityConfiguration,
            )],
        );
        verifier.client_metadata.entity_id = Some(entity_id.to_string());
        verifier
    }

    #[test]
    fn a_verifier_identified_by_its_entity_id_is_a_connection_keyed_by_it() {
        let mut connections = Connections::new();
        let verifier = federation_verifier("https://verifier.example");

        let connection = connections
            .update_last_interaction_or_insert_new(&verifier)
            .unwrap()
            .clone();
        assert_eq!(
            connection.key,
            ConnectionKey::EntityId("https://verifier.example".to_string())
        );
        assert_eq!(connection.entity_id.as_deref(), Some("https://verifier.example"));
        assert_eq!(
            connections
                .find(&verifier.client_metadata)
                .map(|connection| &connection.id),
            Some(&connection.id)
        );

        // Again: the same connection.
        let again = connections
            .update_last_interaction_or_insert_new(&verifier)
            .unwrap()
            .clone();
        assert_eq!(again.id, connection.id);
        assert_eq!(connections.0.len(), 1);

        // Another Entity Identifier, or an issuer with a DID and the same Entity Identifier: other connections.
        connections
            .update_last_interaction_or_insert_new(&federation_verifier("https://verifier.example/other"))
            .unwrap();
        let issuer = connections
            .update_last_interaction_or_insert_new(&issuer(
                "https://verifier.example",
                "Verifier",
                "did:web:verifier.example",
                Some("https://verifier.example"),
            ))
            .unwrap()
            .clone();
        assert_eq!(connections.0.len(), 3);
        assert_ne!(issuer.id, connection.id);
        assert_eq!(
            connections
                .find(&verifier.client_metadata)
                .map(|connection| &connection.id),
            Some(&connection.id)
        );
    }

    #[test]
    fn an_entity_id_alone_identifies_nobody() {
        let mut connections = Connections::new();
        connections
            .update_last_interaction_or_insert_new(&federation_verifier("https://verifier.example"))
            .unwrap();
        // An unverified issuer has an Entity Identifier and no proof (ADR 0005).
        let mut unverified = federation_verifier("https://verifier.example");
        unverified.client_metadata.proofs = vec![];

        assert!(connections.update_last_interaction_or_insert_new(&unverified).is_err());
        assert_eq!(connections.0.len(), 1);
    }

    #[test]
    fn a_connection_of_a_federation_verifier_is_stored_with_its_entity_id() {
        let mut connections = Connections::new();
        let connection = connections
            .update_last_interaction_or_insert_new(&federation_verifier("https://verifier.example"))
            .unwrap()
            .clone();

        let stored = serde_json::to_value(&connection).unwrap();
        assert_eq!(
            stored["key"],
            serde_json::json!({ "entity_id": "https://verifier.example" })
        );
        assert_eq!(
            stored["proofs"],
            serde_json::json!([{
                "identity": "openid_federation:https://verifier.example",
                "method": "entity_configuration"
            }])
        );
        let read: Connection = serde_json::from_value(stored).unwrap();
        assert_eq!(read.key, connection.key);
        assert_eq!(read.proofs, connection.proofs);
    }

    fn ecosystem(name: &str) -> EcosystemProfile {
        EcosystemProfile {
            logo_uri: None,
            name: name.to_string(),
            description: None,
            ecosystem_leader: crate::state::user_prompt::Member {
                logo_uri: None,
                name: name.to_string(),
                description: None,
                identifier: None,
            },
            member_count: 0,
            members: vec![],
        }
    }

    #[test]
    fn a_failed_ecosystems_check_keeps_the_ecosystems_found_before() {
        let mut connection = Connection::default();

        let (ecosystems, check) = EcosystemsCheck::outcome(Ok(vec![ecosystem("Ecosystem One")]));
        connection.update_ecosystems(ecosystems, Some(check.clone()));
        assert_eq!(connection.ecosystems, Some(vec![ecosystem("Ecosystem One")]));

        let (ecosystems, failed_check) =
            EcosystemsCheck::outcome(Err(EcosystemsUnavailable("unreachable".to_string())));
        connection.update_ecosystems(ecosystems, Some(failed_check.clone()));

        assert_eq!(connection.ecosystems, Some(vec![ecosystem("Ecosystem One")]));
        let recorded = connection.ecosystems_check.unwrap();
        assert!(!recorded.resolved);
        assert_eq!(recorded.last_checked, failed_check.last_checked);
        assert_eq!(recorded.last_resolved, check.last_resolved);
    }

    /// Versions 0.19.3 and 0.19.4 stored the trust chain into each ecosystem.
    #[test]
    fn ecosystems_stored_with_a_trust_chain_still_load() {
        let stored = serde_json::json!({
            "logo_uri": null,
            "name": "Ecosystem One",
            "description": null,
            "ecosystem_leader": { "logo_uri": null, "name": "Ecosystem One", "description": null },
            "member_count": 0,
            "members": [],
            "trust_chain": [{ "logo_uri": null, "name": "Leaf", "description": null }],
        });

        let loaded: EcosystemProfile = serde_json::from_value(stored).unwrap();

        assert_eq!(loaded, ecosystem("Ecosystem One"));
    }

    #[test]
    fn a_resolved_ecosystems_check_without_ecosystems_clears_them() {
        let mut connection = Connection {
            ecosystems: Some(vec![ecosystem("Ecosystem One")]),
            ..Default::default()
        };

        let (ecosystems, check) = EcosystemsCheck::outcome(Ok(vec![]));
        connection.update_ecosystems(ecosystems, Some(check));

        assert_eq!(connection.ecosystems, None);
        assert!(connection.ecosystems_check.unwrap().resolved);
    }
}
