use crate::identity::{ConnectionKey, Identity, Proof};
use oid4vci::credential_issuer::credential_configurations_supported::CredentialConfigurationsSupportedObject;
use oid4vci::credential_offer::TxCodeConstraints;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use ts_rs::TS;

use crate::state::{
    core_utils::history_event::HistoryEvent,
    did::validate_domain_linkage::{ValidationResult, ValidationStatus},
};

use super::credentials::credential_query_matching::RequestedCredential;
use super::did::validate_linked_verifiable_presentations::LinkedVerifiableCredentialData;

/// "User prompts" are a way for the backend to communicate a desired/required user interaction to the frontend.
/// This application design leaves it up to the frontend how it wants to handle such "user prompts".
/// Having too much frontend logic in the backend would pollute the loose coupling and make it a lot harder to maintain.
/// For example, the backend can "ask" the frontend to redirect the user to a specific page (e.g. the welcome page).
/// Another example would be that the backend requires some user input to continue, but does not want to be specific about what
/// is displayed to the user exactly.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, TS)]
#[serde(tag = "type")]
#[serde(deny_unknown_fields)]
#[ts(export, export_to = "bindings/user_prompt/CurrentUserPrompt.ts")]
pub enum CurrentUserPrompt {
    #[serde(rename = "redirect")]
    Redirect { target: String },
    #[serde(rename = "password-required")]
    PasswordRequired,
    #[serde(rename = "accept-connection")]
    AcceptConnection {
        client_metadata: ClientMetadata,
        // The connection_data field is optional, None means that the user has never interacted with this connection before.
        #[ts(optional)]
        #[serde(skip_serializing_if = "Option::is_none")]
        connection_data: Option<ConnectionData>,
        domain_validation: Box<ValidationResult>,
        #[ts(optional)]
        #[serde(skip_serializing_if = "Option::is_none")]
        linked_verifiable_presentations: Option<Vec<LinkedVerifiableCredentialData>>,
        #[ts(optional)]
        #[serde(skip_serializing_if = "Option::is_none")]
        ecosystems: Option<Vec<EcosystemProfile>>,
    },
    #[serde(rename = "credential-offer")]
    CredentialOffer {
        issuer_name: String,
        #[ts(optional)]
        logo_uri: Option<String>,
        #[ts(type = "Record<string, any>")]
        credential_configurations: HashMap<String, CredentialConfigurationsSupportedObject>,
        #[ts(
            optional,
            type = "{ input_mode?: 'numeric' | 'text'; length?: number; description?: string }"
        )]
        tx_code: Option<TxCodeConstraints>,
    },
    #[serde(rename = "share-credentials")]
    ShareCredentials {
        client_name: String,
        #[ts(optional)]
        logo_uri: Option<String>,
        #[ts(optional)]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        connection_url: Option<String>,
        /// The result of the domain linkage check of `connection_url`, when it was checked.
        #[ts(optional)]
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain_validation: Option<ValidationStatus>,
        requested_credentials: Vec<RequestedCredential>,
        // If this is set to `true`, then this means that the credentials being requested are required during an
        // OID4VCI Interactive Authorization flow.
        #[serde(default)]
        is_interactive: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TS)]
#[ts(export, export_to = "bindings/user_prompt/ClientMetadata.ts")]
pub struct ClientMetadata {
    pub client_name: String,
    pub logo_uri: Option<String>,
    pub connection_url: String,
    pub redirect_uri: Option<String>,
    /// The identities of the party the wallet has verified, and how (ADR 0004). Empty while the party is not verified:
    /// an OID4VCI issuer verified with neither a DID document nor a certificate gets a
    /// [`crate::identity::ProofMethod::CredentialSignature`] proof only from the credential it signs (ADR 0005). Stored as `client_id`
    /// before `AppState` version 2.
    pub proofs: Vec<Proof>,
    /// The counterparty's OpenID Federation Entity Identifier, where it differs from `connection_url`: an OID4VCI
    /// issuer's `credential_issuer`, as received (DIIP v5, Appendix B, "Entity Identifier"). Its Entity Configuration
    /// is at this identifier with `/.well-known/openid-federation` appended, path included (OpenID Federation 1.0,
    /// Section 9). For a verifier, the Entity Identifier of its `openid_federation:` Client Identifier, which an
    /// [`crate::identity::ProofMethod::EntityConfiguration`] proof verifies (ADR 0007); `None` for one identified by a
    /// DID: its federation is looked up at `connection_url`.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
}

impl ClientMetadata {
    /// The first identity a proof verifies, `None` while the party is not verified.
    pub fn verified_identity(&self) -> Option<&Identity> {
        self.proofs
            .iter()
            .find(|proof| proof.method.verifies())
            .map(|proof| &proof.identity)
    }

    /// The key of the connection to the party, see [`ConnectionKey::of`].
    pub fn connection_key(&self) -> Option<ConnectionKey> {
        ConnectionKey::of(&self.connection_url, &self.proofs)
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, TS)]
#[ts(export, export_to = "bindings/user_prompt/ConnectionData.ts")]
pub struct ConnectionData {
    pub first_interacted_at: String,
    pub last_interacted_at: String,
    pub interactions: Vec<HistoryEvent>,
}

/// The `ssi-agent` `/public/ecosystem-profile` endpoint returns this struct's fields in camelCase; the aliases let us
/// deserialize that response while still serializing snake_case to the frontend.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, TS)]
#[ts(export, export_to = "bindings/user_prompt/EcosystemProfile.ts")]
pub struct EcosystemProfile {
    #[serde(alias = "logoUri")]
    pub logo_uri: Option<String>,
    pub name: String,
    pub description: Option<String>,
    #[serde(alias = "ecosystemLeader")]
    pub ecosystem_leader: Member,
    #[serde(alias = "memberCount")]
    pub member_count: usize,
    /// Omitted entirely by `ssi-agent` when it sends no members; `member_count` is the total.
    #[serde(default)]
    pub members: Vec<Member>,
}

/// Same camelCase-deserialize/snake_case-serialize split as `EcosystemProfile`, to match `ssi-agent`'s `Member` struct.
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, TS)]
#[ts(export, export_to = "bindings/user_prompt/Member.ts")]
pub struct Member {
    #[serde(alias = "logoUri")]
    pub logo_uri: Option<String>,
    pub name: String,
    pub description: Option<String>,
    /// The member's own URL, named `domain` before `ssi-agent` renamed it. A `String`, not a
    /// `Url`: display-only, and a value that does not parse should not cost the whole profile.
    #[serde(alias = "domain")]
    pub identifier: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::did::validate_domain_linkage::ValidationStatus;

    #[test]
    fn test_serialize_current_user_prompt() {
        let prompt = CurrentUserPrompt::Redirect {
            target: "welcome".to_string(),
        };

        let serialized = serde_json::to_string(&prompt).unwrap();
        assert_eq!(serialized, r#"{"type":"redirect","target":"welcome"}"#);

        let prompt = CurrentUserPrompt::PasswordRequired;
        assert_eq!(
            serde_json::to_string(&prompt).unwrap(),
            r#"{"type":"password-required"}"#
        );

        let prompt = CurrentUserPrompt::AcceptConnection {
            client_metadata: ClientMetadata {
                client_name: "Test Client".to_string(),
                logo_uri: None,
                connection_url: "https://example.com".to_string(),
                redirect_uri: Some("https://example.com".to_string()),
                proofs: vec![Proof::new(
                    Identity::did("did:example:123").unwrap(),
                    crate::identity::ProofMethod::SignedRequest,
                )],
                entity_id: None,
            },
            connection_data: None,
            domain_validation: Box::new(ValidationResult {
                status: ValidationStatus::default(),
                url: "https://example.com".parse().unwrap(),
                name: None,
                logo_uri: None,
                issuance_date: None,
                message: None,
            }),
            linked_verifiable_presentations: Default::default(),
            ecosystems: None,
        };
        assert_eq!(
            serde_json::to_string(&prompt).unwrap(),
            r#"{"type":"accept-connection","client_metadata":{"client_name":"Test Client","logo_uri":null,"connection_url":"https://example.com","redirect_uri":"https://example.com","proofs":[{"identity":"did:example:123","method":"signed_request"}]},"domain_validation":{"status":"Unknown","url":"https://example.com/"}}"#
        );
    }

    /// The shape `ssi-agent` served before it gained `members` and renamed `domain` to
    /// `identifier`. Neither omission may fail the profile.
    #[test]
    fn deserialize_legacy_ecosystem_profile() {
        let response = serde_json::json!({
            "logoUri": "https://cdn.example.com/images/ecosystem.png",
            "name": "Mira's Ecosystem",
            "description": "Ecosystem to test member display properties",
            "ecosystemLeader": {
                "name": "Mira",
                "logoUri": "https://cdn.example.com/demo/mira.png",
                "domain": "https://mira.example.com/"
            },
            "memberCount": 2
        });

        let profile: EcosystemProfile = serde_json::from_value(response).unwrap();

        assert_eq!(profile.name, "Mira's Ecosystem");
        assert_eq!(profile.member_count, 2);
        assert!(profile.members.is_empty());
        assert_eq!(
            profile.ecosystem_leader.identifier.as_deref(),
            Some("https://mira.example.com/")
        );
    }

    /// The current shape, including an identifier `ssi-agent` could not resolve.
    #[test]
    fn deserialize_ecosystem_profile_with_members_and_identifiers() {
        let response = serde_json::json!({
            "logoUri": "https://cdn.example.com/images/ecosystem.png",
            "name": "Mira's Ecosystem",
            "description": null,
            "ecosystemLeader": {
                "name": "Mira",
                "logoUri": null,
                "description": null,
                "identifier": "https://mira.example.com/"
            },
            "memberCount": 2,
            "members": [
                {
                    "logoUri": null,
                    "name": "Member One",
                    "description": null,
                    "identifier": "https://one.example.com/"
                },
                {
                    "logoUri": null,
                    "name": "Member Two",
                    "description": null,
                    "identifier": null
                }
            ]
        });

        let profile: EcosystemProfile = serde_json::from_value(response).unwrap();

        assert_eq!(profile.members.len(), 2);
        assert_eq!(
            profile.members[0].identifier.as_deref(),
            Some("https://one.example.com/")
        );
        assert_eq!(profile.members[1].identifier, None);
    }
}
