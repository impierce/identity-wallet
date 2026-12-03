pub mod actions;
pub mod reducers;

use crate::error::AppError;
use crate::state::{
    did::{
        validate_domain_linkage::ValidationStatus,
        validate_linked_verifiable_presentations::LinkedVerifiableCredentialData,
    },
    qr_code::reducers::accept_connection::EcosystemsUnavailable,
    user_prompt::EcosystemProfile,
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

    pub fn contains(&self, did: &str) -> bool {
        self.0.iter().any(|connection| connection.did == did)
    }

    /// Inserts a new connection into the list of connections if it does not already exist. If it does exist, refreshes
    /// its display data with what was just fetched, updates the last interaction time and returns a reference to the
    /// connection.
    ///
    /// Connections are keyed by DID, so a counterparty whose DID is not known yet (an unverified OID4VCI issuer before
    /// its credential was verified, see ADR 0005) cannot become a connection.
    pub fn update_last_interaction_or_insert_new(
        &mut self,
        pending_connection_data: &PendingConnectionData,
    ) -> Result<&mut Connection, AppError> {
        let client_metadata = &pending_connection_data.client_metadata;
        let url = &client_metadata.connection_url;
        let name = &client_metadata.client_name;
        let did = client_metadata.client_id.clone().ok_or_else(|| {
            AppError::UntrustedError(format!(
                "The identity of {url} is not verified, so it cannot be a connection"
            ))
        })?;
        let did_string = did.to_string();

        // We use indexing here to avoid ending up with the Option return of get/get_mut even though push never fails, in turn avoiding error handling on something that actually cannot fail.
        let connection_index = if let Some(index) = self.0.iter().position(|connection| connection.did == did_string) {
            info!("Updating existing connection: {name}, {url}, {did}");
            let connection = &mut self.0[index];
            // The `id` is kept even if the name or url changed, since history events and credentials refer to it.
            connection.name = name.to_string();
            connection.url = url.to_string();
            connection.domain_validation = pending_connection_data.domain_validation.clone();
            connection.linked_verifiable_presentations =
                pending_connection_data.linked_verifiable_presentations.clone();
            // A verifier with the same DID knows no Entity Identifier, and its ecosystems were looked up at its URL: the
            // issuer's Entity Identifier is kept, with the ecosystems found at it.
            let keeps_entity_id = client_metadata.entity_id.is_none() && connection.entity_id.is_some();
            if !keeps_entity_id {
                connection.entity_id = client_metadata.entity_id.clone();
                connection.update_ecosystems(
                    pending_connection_data.ecosystems.clone(),
                    pending_connection_data.ecosystems_check.clone(),
                );
            }
            connection.update_last_interaction_time();
            index
        } else {
            info!("Inserting new connection: {name}, {url}, {did}");
            self.0.push(Connection::new(
                name.to_string(),
                url.to_string(),
                did_string,
                pending_connection_data.domain_validation.clone(),
                pending_connection_data.linked_verifiable_presentations.clone(),
                pending_connection_data.ecosystems.clone(),
            ));
            let index = self.0.len() - 1;
            self.0[index].ecosystems_check = pending_connection_data.ecosystems_check.clone();
            self.0[index].entity_id = client_metadata.entity_id.clone();
            index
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
    pub did: String,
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
    /// for verifiers, and for issuers stored before it was recorded: `url` is used instead.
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

impl Connection {
    pub fn new(
        name: String,
        url: String,
        did: String,
        domain_validation: Option<(ValidationStatus, String)>,
        linked_verifiable_presentations: Option<Vec<LinkedVerifiableCredentialData>>,
        ecosystems: Option<Vec<EcosystemProfile>>,
    ) -> Self {
        // TODO(ngdil): Temporary solution to support NGDIL demo, replace with different unique identifier to distinguish connection
        // The DID is part of the hash: connections are keyed by DID, so two with the same name and URL but different DIDs
        // (an issuer that signs with a new `did:jwk`, see ADR 0005) must not share an id. The fields are hashed as a JSON
        // array, so that no two triples give the same bytes. Stored connections keep their ids.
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
    use crate::state::user_prompt::ClientMetadata;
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
        assert!(connections.contains(did.as_str()));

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
        assert!(connections.contains(did.as_str()));

        // A different DID is a different connection, even when the display name and url is identical.
        let other_did = Did::from_str("did:example:456").unwrap();
        let connection = connections
            .update_last_interaction_or_insert_new(&pending_connection_data(url, name, other_did.clone()))
            .unwrap();
        assert_eq!(connection.url, url);
        assert_eq!(connection.name, name);
        assert_eq!(connection.first_interacted, connection.last_interacted);
        assert_eq!(connections.0.len(), 2);
        assert!(connections.contains(did.as_str()));
        assert!(connections.contains(other_did.as_str()));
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
                did.to_string(),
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
