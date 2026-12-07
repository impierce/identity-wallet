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

    /// The connection an interaction with the counterparty `did` belongs to. Connections are keyed by DID and, for an
    /// issuer, its Entity Identifier (`entity_id`, the Credential Issuer Identifier): the tenants of a multi-tenant
    /// agent may sign with one DID, and each is a connection of its own.
    ///
    /// - With an Entity Identifier: the connection with that DID and Entity Identifier, else one with that DID and no
    ///   Entity Identifier (stored before it was recorded, or met as a verifier), which the issuer then takes over.
    /// - Without one (a verifier, a SIOPv2 relying party): the connection with that DID, the most recently used one
    ///   when the DID has several.
    pub fn position(&self, did: &str, entity_id: Option<&str>) -> Option<usize> {
        let mut same_did = self
            .0
            .iter()
            .enumerate()
            .filter(|(_, connection)| connection.did.as_deref() == Some(did));
        match entity_id {
            Some(entity_id) => {
                let same_did: Vec<_> = same_did.collect();
                same_did
                    .iter()
                    .find(|(_, connection)| connection.entity_id.as_deref() == Some(entity_id))
                    .or_else(|| same_did.iter().find(|(_, connection)| connection.entity_id.is_none()))
                    .map(|(index, _)| *index)
            }
            None => {
                let first = same_did.next();
                same_did
                    .fold(first, |latest, candidate| match latest {
                        Some(latest) if !used_later(candidate.1, latest.1) => Some(latest),
                        _ => Some(candidate),
                    })
                    .map(|(index, _)| index)
            }
        }
    }

    /// The connection an interaction with the counterparty `client_metadata` describes belongs to: by its DID
    /// ([`Self::position`]), or, for a verifier identified by its OpenID Federation Entity Identifier and no DID
    /// (`ClientMetadata::identified_by_entity_id`, ADR 0007), the connection with no DID and that Entity Identifier.
    pub fn position_of(&self, client_metadata: &ClientMetadata) -> Option<usize> {
        match (&client_metadata.client_id, &client_metadata.entity_id) {
            (Some(did), entity_id) => self.position(did.as_str(), entity_id.as_deref()),
            (None, Some(entity_id)) if client_metadata.identified_by_entity_id => self
                .0
                .iter()
                .position(|connection| connection.did.is_none() && connection.entity_id.as_deref() == Some(entity_id)),
            _ => None,
        }
    }

    /// The connection [`Self::position_of`] finds.
    pub fn find_of(&self, client_metadata: &ClientMetadata) -> Option<&Connection> {
        self.position_of(client_metadata).map(|index| &self.0[index])
    }

    /// The connection [`Self::position`] finds.
    pub fn find(&self, did: &str, entity_id: Option<&str>) -> Option<&Connection> {
        self.position(did, entity_id).map(|index| &self.0[index])
    }

    /// Inserts a new connection into the list of connections if it does not already exist. If it does exist, refreshes
    /// its display data with what was just fetched, updates the last interaction time and returns a reference to the
    /// connection.
    ///
    /// Connections are keyed by DID and Entity Identifier ([`Self::position`]), so a counterparty whose DID is not
    /// known yet (an unverified OID4VCI issuer before its credential was verified, see ADR 0005) cannot become a
    /// connection.
    pub fn update_last_interaction_or_insert_new(
        &mut self,
        pending_connection_data: &PendingConnectionData,
    ) -> Result<&mut Connection, AppError> {
        let client_metadata = &pending_connection_data.client_metadata;
        let url = &client_metadata.connection_url;
        let name = &client_metadata.client_name;
        // A counterparty is identified by its DID, or a verifier by its Entity Identifier (ADR 0007).
        let identified_by_entity_id = client_metadata.identified_by_entity_id && client_metadata.entity_id.is_some();
        if client_metadata.client_id.is_none() && !identified_by_entity_id {
            return Err(AppError::UntrustedError(format!(
                "The identity of {url} is not verified, so it cannot be a connection"
            )));
        }
        let did = client_metadata.client_id.as_ref().map(ToString::to_string);
        let identifier = did
            .as_deref()
            .or(client_metadata.entity_id.as_deref())
            .unwrap_or_default();

        // We use indexing here to avoid ending up with the Option return of get/get_mut even though push never fails, in turn avoiding error handling on something that actually cannot fail.
        let connection_index = if let Some(index) = self.position_of(client_metadata) {
            info!("Updating existing connection: {name}, {url}, {identifier}");
            let connection = &mut self.0[index];
            // A verifier with the same DID knows no Entity Identifier, and its ecosystems were looked up at its URL: the
            // connection stays the issuer's, with its Entity Identifier, display data and the ecosystems found at it.
            // With issuers sharing the DID, the verifier would otherwise rename whichever was used last.
            if !connection.stays_issuers(client_metadata) {
                // The `id` is kept even if the name or url changed, since history events and credentials refer to it.
                connection.name = name.to_string();
                connection.url = url.to_string();
                connection.domain_validation = pending_connection_data.domain_validation.clone();
                connection.linked_verifiable_presentations =
                    pending_connection_data.linked_verifiable_presentations.clone();
                connection.entity_id = client_metadata.entity_id.clone();
                connection.update_ecosystems(
                    pending_connection_data.ecosystems.clone(),
                    pending_connection_data.ecosystems_check.clone(),
                );
            }
            connection.update_last_interaction_time();
            index
        } else {
            info!("Inserting new connection: {name}, {url}, {identifier}");
            let mut connection = Connection::new(
                name.to_string(),
                url.to_string(),
                did,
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
    /// The DID the counterparty is identified by. Absent for a verifier identified by its OpenID Federation Entity
    /// Identifier (`entity_id`) instead (ADR 0007).
    #[ts(optional)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub did: Option<String>,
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
    /// for verifiers identified by a DID, and for issuers stored before it was recorded: `url` is used instead. Part
    /// of the connection's key next to `did` ([`Connections::position`]), its only key for a verifier without DID
    /// ([`Connections::position_of`]), and part of the id of a connection created with it.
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
        self.id = sha256::digest(serde_json::json!([self.name, self.url, self.did, entity_id]).to_string()).to_string();
        self.entity_id = Some(entity_id.to_string());
    }

    pub fn new(
        name: String,
        url: String,
        did: Option<String>,
        domain_validation: Option<(ValidationStatus, String)>,
        linked_verifiable_presentations: Option<Vec<LinkedVerifiableCredentialData>>,
        ecosystems: Option<Vec<EcosystemProfile>>,
    ) -> Self {
        // TODO(ngdil): Temporary solution to support NGDIL demo, replace with different unique identifier to distinguish connection
        // The DID is part of the hash: connections are keyed by DID (and an issuer's Entity Identifier, added to the hash
        // by `set_entity_id_of_new`), so two with the same name and URL but different DIDs (an issuer that signs with a
        // new `did:jwk`, see ADR 0005) must not share an id. The fields are hashed as a JSON array, so that no two tuples
        // give the same bytes. Stored connections keep their ids.
        let id = sha256::digest(serde_json::json!([name, url, did]).to_string()).to_string();
        let current_datetime = DateUtils::new_date_string();
        Self {
            id,
            name,
            url,
            did,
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
    use std::str::FromStr;

    use crate::state::core_utils::PendingConnectionData;
    use identity_kit::did::Did;

    use super::*;

    fn pending_connection_data(url: &str, name: &str, did: Did) -> PendingConnectionData {
        PendingConnectionData {
            client_metadata: ClientMetadata {
                client_name: name.to_string(),
                logo_uri: None,
                connection_url: url.to_string(),
                redirect_uri: None,
                client_id: Some(did),
                entity_id: None,
                identified_by_entity_id: false,
            },
            domain_validation: None,
            linked_verifiable_presentations: None,
            ecosystems: None,
            ecosystems_check: None,
        }
    }

    #[test]
    fn an_issuer_entity_id_is_kept_when_the_same_did_verifies() {
        let mut connections = Connections::new();
        let did = Did::from_str("did:example:123").unwrap();
        let mut issuer = pending_connection_data("https://agent.example", "Issuer", did.clone());
        issuer.client_metadata.entity_id = Some("https://agent.example/tenants/a".to_string());
        issuer.ecosystems = Some(vec![]);

        connections.update_last_interaction_or_insert_new(&issuer).unwrap();
        assert_eq!(
            connections.0[0].entity_id.as_deref(),
            Some("https://agent.example/tenants/a")
        );

        // As a verifier, the same DID comes with no Entity Identifier, and ecosystems looked up at its URL.
        connections
            .update_last_interaction_or_insert_new(&pending_connection_data("https://agent.example", "Issuer", did))
            .unwrap();
        assert_eq!(
            connections.0[0].entity_id.as_deref(),
            Some("https://agent.example/tenants/a")
        );
        assert_eq!(connections.0[0].ecosystems, Some(vec![]));
    }

    fn tenant(name: &str, entity_id: Option<&str>) -> PendingConnectionData {
        let mut tenant = pending_connection_data(
            "https://agent.example",
            name,
            Did::from_str("did:web:agent.example").unwrap(),
        );
        tenant.client_metadata.entity_id = entity_id.map(str::to_string);
        tenant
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
                .find("did:web:agent.example", Some("https://agent.example/tenants/b"))
                .map(|c| &c.id),
            Some(&b.id)
        );
    }

    #[test]
    fn a_connection_without_entity_id_is_taken_over_by_the_first_issuer_under_its_did() {
        let mut connections = Connections::new();
        // Stored before the Entity Identifier was recorded, or met as a verifier.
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

        assert_eq!(connections.position("did:web:agent.example", None), Some(0));
        let verifier = connections
            .update_last_interaction_or_insert_new(&tenant("Verifier", None))
            .unwrap()
            .clone();
        assert_eq!(connections.0.len(), 2);
        assert_eq!(verifier.id, connections.0[0].id);
        // The connection stays the issuer's, as for a single issuer: its Entity Identifier and its name.
        assert_eq!(verifier.entity_id.as_deref(), Some("https://agent.example/tenants/a"));
        assert_eq!(verifier.name, "A");
        assert_ne!(verifier.last_interacted, "2026-01-02T00:00:00+00:00");
        assert!(verifier.stays_issuers(&tenant("Verifier", None).client_metadata));
        assert!(!verifier.stays_issuers(&tenant("A", Some("https://agent.example/tenants/a")).client_metadata));
        assert_eq!(connections.0[1].name, "B");

        // Fractions of seconds and other offsets compare as times, not as text.
        connections.0[0].last_interacted = "2026-01-01T00:00:00+00:00".to_string();
        connections.0[1].last_interacted = "2026-01-01T01:00:00.5+02:00".to_string();
        assert_eq!(connections.position("did:web:agent.example", None), Some(0));
        connections.0[1].last_interacted = "2026-01-01T00:00:00.5+00:00".to_string();
        assert_eq!(connections.position("did:web:agent.example", None), Some(1));
        assert_eq!(connections.position("did:web:other.example", None), None);

        // On a tie the first wins; a time that does not parse counts as earlier.
        connections.0[1].last_interacted = connections.0[0].last_interacted.clone();
        assert_eq!(connections.position("did:web:agent.example", None), Some(0));
        connections.0[0].last_interacted = "not a time".to_string();
        assert_eq!(connections.position("did:web:agent.example", None), Some(1));
    }

    #[test]
    fn test_update_or_insert() {
        let mut connections = Connections::new();
        let url = "https://example.com";
        let name = "Example";
        let did = Did::from_str("did:example:123").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 1);
        assert!(connections.find(did.as_str(), None).is_some());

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
        let did = Did::from_str("did:example:123").unwrap();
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
        let did = Did::from_str("did:example:123").unwrap();
        let url = "https://example.com";
        let name = "Example";
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 1);
        assert!(connections.find(did.as_str(), None).is_some());

        // A different DID is a different connection, even when the display name and url is identical.
        let other_did = Did::from_str("did:example:456").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, other_did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 2);
        assert!(connections.find(did.as_str(), None).is_some());
        assert!(connections.find(other_did.as_str(), None).is_some());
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
                Some(did.to_string()),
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
    fn a_counterparty_without_a_did_does_not_become_a_connection() {
        let mut connections = Connections::new();
        let mut unverified =
            pending_connection_data("https://example.com", "Example", "did:example:123".parse().unwrap());
        unverified.client_metadata.client_id = None;

        assert!(connections.update_last_interaction_or_insert_new(&unverified).is_err());
        assert!(connections.0.is_empty());
    }

    #[test]
    fn the_id_of_a_connection_with_a_did_is_as_before() {
        let connection = Connection::new(
            "Example".to_string(),
            "https://example.com".to_string(),
            Some("did:example:123".to_string()),
            None,
            None,
            None,
        );

        let id = sha256::digest(serde_json::json!(["Example", "https://example.com", "did:example:123"]).to_string());
        assert_eq!(connection.id, id);
    }

    fn federation_verifier(entity_id: &str) -> PendingConnectionData {
        let mut verifier = pending_connection_data(
            "https://verifier.example",
            "Verifier",
            Did::from_str("did:example:0").unwrap(),
        );
        verifier.client_metadata.client_id = None;
        verifier.client_metadata.entity_id = Some(entity_id.to_string());
        verifier.client_metadata.identified_by_entity_id = true;
        verifier
    }

    #[test]
    fn a_verifier_identified_by_its_entity_id_is_a_connection_without_did() {
        let mut connections = Connections::new();
        let verifier = federation_verifier("https://verifier.example");

        let connection = connections
            .update_last_interaction_or_insert_new(&verifier)
            .unwrap()
            .clone();
        assert_eq!(connection.did, None);
        assert_eq!(connection.entity_id.as_deref(), Some("https://verifier.example"));
        assert_eq!(
            connections.find_of(&verifier.client_metadata).map(|c| &c.id),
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
        let mut issuer = tenant("Verifier", Some("https://verifier.example"));
        issuer.client_metadata.connection_url = "https://verifier.example".to_string();
        let issuer = connections
            .update_last_interaction_or_insert_new(&issuer)
            .unwrap()
            .clone();
        assert_eq!(connections.0.len(), 3);
        assert_ne!(issuer.id, connection.id);
        assert_eq!(
            connections.find_of(&verifier.client_metadata).map(|c| &c.id),
            Some(&connection.id)
        );
    }

    #[test]
    fn an_entity_id_alone_identifies_only_a_federation_verifier() {
        let mut connections = Connections::new();
        connections
            .update_last_interaction_or_insert_new(&federation_verifier("https://verifier.example"))
            .unwrap();
        // An unverified issuer has an Entity Identifier and no DID too, but is not identified by it (ADR 0005).
        let mut unverified = federation_verifier("https://verifier.example");
        unverified.client_metadata.identified_by_entity_id = false;

        assert_eq!(connections.find_of(&unverified.client_metadata), None);
        assert!(connections.update_last_interaction_or_insert_new(&unverified).is_err());
    }

    #[test]
    fn a_connection_without_did_is_stored_without_one() {
        let mut connections = Connections::new();
        let connection = connections
            .update_last_interaction_or_insert_new(&federation_verifier("https://verifier.example"))
            .unwrap()
            .clone();

        let stored = serde_json::to_value(&connection).unwrap();
        assert!(stored.get("did").is_none());
        let read: Connection = serde_json::from_value(stored).unwrap();
        assert_eq!(read.did, None);

        // Connections stored before keep their DID.
        let before: Connection = serde_json::from_value(serde_json::json!({
            "id": "id", "name": "Example", "url": "https://example.com", "did": "did:example:123",
            "verified": false, "first_interacted": "", "last_interacted": ""
        }))
        .unwrap();
        assert_eq!(before.did.as_deref(), Some("did:example:123"));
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
