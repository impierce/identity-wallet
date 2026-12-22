use crate::state::trust_anchors::{certificate, TrustAnchor, TrustAnchorSource};
use crate::state::APP_STATE_VERSION;
use crate::{error::AppError, state::AppState};
use log::{debug, warn};
use serde_json::{json, Map, Value};

/// This function is used to migrate the app state from one version to the next.
pub fn apply_state_migrations(
    mut app_state_object: serde_json::Map<String, serde_json::Value>,
    mut current_version: u32,
) -> Result<AppState, AppError> {
    while current_version < APP_STATE_VERSION {
        match current_version {
            0 => migrate_v0_to_v1(&mut app_state_object)?,
            1 => migrate_v1_to_v2(&mut app_state_object)?,
            2 => migrate_v2_to_v3(&mut app_state_object)?,
            _ => {
                return Err(AppError::AppStateMigrationError(
                    current_version,
                    APP_STATE_VERSION,
                    "Unsupported AppState version".to_string(),
                ))
            }
        }

        let previous_version = current_version;

        current_version = app_state_object
            .get("version")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .ok_or_else(|| AppError::Error("Failed to get version while migrating AppState".to_string()))?;

        debug!("Successfully migrated AppState version from {previous_version} to {current_version}");
    }

    let app_state_value = serde_json::Value::Object(app_state_object);
    // If somehow the AppState updates weren't successful after all, the function will throw an error trying to deserialize here
    let app_state: AppState = serde_json::from_value(app_state_value)?;

    Ok(app_state)
}

/// A new field `version` is added which marks the beginning of versioning the AppState.
fn migrate_v0_to_v1(app_state_object: &mut Map<String, Value>) -> anyhow::Result<(), AppError> {
    app_state_object.insert("version".to_string(), Value::from(1));
    Ok(())
}

/// Connections verified by proofs (ADR 0004): a connection's `did` becomes its `key` and a proof of that DID, as does
/// the `client_id` of the client metadata of a pending `accept_connection` prompt. Version 1 did not record how a DID
/// was verified, so the proof's method is `migrated`, and the connection is keyed by the DID until it is verified again
/// and found by that DID.
///
/// A verifier identified by its Entity Identifier has no DID (ADR 0007): its connection is keyed by its `entity_id`, and
/// the client metadata `identified_by_entity_id` becomes a `migrated` proof of the Entity Identifier. An issuer's
/// `entity_id` stays on its connection (ADR 0006).
fn migrate_v1_to_v2(app_state_object: &mut Map<String, Value>) -> anyhow::Result<(), AppError> {
    if let Some(connections) = app_state_object.get_mut("connections").and_then(Value::as_array_mut) {
        for connection in connections.iter_mut().filter_map(Value::as_object_mut) {
            let did = take_did(connection, "did");
            let entity_id = non_empty_string(connection.get("entity_id"));
            let (key, proofs) = match (did, entity_id) {
                (None, Some(entity_id)) => (json!({ "entity_id": entity_id }), migrated_entity_id_proofs(entity_id)),
                (did, _) => (json!({ "did": did.clone().unwrap_or_default() }), migrated_proofs(did)),
            };
            connection.insert("key".to_string(), key);
            connection.insert("proofs".to_string(), proofs);
        }
    }

    if let Some(client_metadata) = app_state_object
        .get_mut("current_user_prompt")
        .and_then(|prompt| prompt.get_mut("client_metadata"))
        .and_then(Value::as_object_mut)
    {
        let did = take_did(client_metadata, "client_id");
        let identified_by_entity_id = client_metadata.remove("identified_by_entity_id") == Some(Value::Bool(true));
        let entity_id = non_empty_string(client_metadata.get("entity_id"));
        let proofs = match (did, entity_id) {
            (None, Some(entity_id)) if identified_by_entity_id => migrated_entity_id_proofs(entity_id),
            (did, _) => migrated_proofs(did),
        };
        client_metadata.insert("proofs".to_string(), proofs);
    }

    app_state_object.insert("version".to_string(), Value::from(2));
    Ok(())
}

/// Removes the field `field` of `object`, and returns it if it is a non-empty string.
fn take_did(object: &mut Map<String, Value>, field: &str) -> Option<String> {
    match object.remove(field) {
        Some(Value::String(did)) if !did.is_empty() => Some(did),
        _ => None,
    }
}

/// Trust anchors (ADR 0004): the trust lists are dropped, since no check used their domains, and the CA certificates
/// of version 2 become trust anchors the user added, enabled. The curated trust anchors are added when the state is
/// loaded, as with every version.
fn migrate_v2_to_v3(app_state_object: &mut Map<String, Value>) -> anyhow::Result<(), AppError> {
    app_state_object.remove("trust_lists");

    let certificates = match app_state_object.remove("trust_anchors") {
        Some(Value::Array(certificates)) => certificates,
        // Already the trust anchors of version 3, in a state saved without its version.
        Some(trust_anchors @ Value::Object(_)) => {
            app_state_object.insert("trust_anchors".to_string(), trust_anchors);
            app_state_object.insert("version".to_string(), Value::from(3));
            return Ok(());
        }
        _ => Vec::new(),
    };
    let anchors = certificates
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|pem| match certificate::read(pem.as_bytes()) {
            Ok((certificate, details)) => Some(TrustAnchor {
                id: details.sha256_thumbprint.clone(),
                name: certificate::subject_name(certificate.as_bytes()).unwrap_or_else(|| details.subject.clone()),
                source: TrustAnchorSource::Added { url: None },
                enabled: true,
                certificate,
                details,
            }),
            Err(error) => {
                warn!("Dropping a trust anchor that is no single certificate: {error:#}");
                None
            }
        })
        .collect::<Vec<_>>();
    app_state_object.insert(
        "trust_anchors".to_string(),
        json!({ "anchors": serde_json::to_value(anchors)? }),
    );

    app_state_object.insert("version".to_string(), Value::from(3));
    Ok(())
}

/// `value` as an owned string, if it is a non-empty string.
fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// The proofs of a verifier identified by its Entity Identifier by version 1 (ADR 0007).
fn migrated_entity_id_proofs(entity_id: String) -> Value {
    json!([{ "identity": format!("openid_federation:{entity_id}"), "method": "migrated" }])
}

/// The proofs of a DID verified by version 1, none without a DID.
fn migrated_proofs(did: Option<String>) -> Value {
    Value::Array(
        did.into_iter()
            .map(|did| json!({ "identity": did, "method": "migrated" }))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use crate::{
        migrations::apply_state_migrations,
        state::{trust_anchors::TrustAnchorSource, AppState},
    };
    use serde_json::{json, Map, Value};

    #[tokio::test]
    async fn test_migrate_v0_to_v1() {
        let rdr =
            std::fs::File::open("../unime/src-tauri/tests/fixtures/states/no_profile_redirect_welcome.json").unwrap();

        let app_state_object: Map<String, Value> = serde_json::from_reader(&rdr).unwrap();
        let app_state = apply_state_migrations(app_state_object, 0).unwrap();
        let app_state_value = serde_json::to_value(&app_state).unwrap();

        let expected_app_state: AppState = serde_json::from_str(
            r#"
        {
            "version": 3,
            "current_user_prompt": {
                "type": "redirect",
                "target": "welcome"
            }
        }
        "#,
        )
        .unwrap();
        let expected_app_state_value = serde_json::to_value(&expected_app_state).unwrap();

        assert_eq!(app_state_value, expected_app_state_value);
    }

    #[test]
    fn test_migrate_v1_to_v2() {
        let app_state_object: Map<String, Value> = serde_json::from_value(json!({
            "version": 1,
            "connections": [{
                "id": "connection",
                "name": "Issuer",
                "url": "https://issuer.example",
                "did": "did:web:issuer.example",
                "verified": false,
                "first_interacted": "2026-01-01T00:00:00Z",
                "last_interacted": "2026-01-01T00:00:00Z"
            }],
            "current_user_prompt": {
                "type": "accept-connection",
                "client_metadata": {
                    "client_name": "Verifier",
                    "logo_uri": null,
                    "connection_url": "https://verifier.example",
                    "redirect_uri": null,
                    "client_id": "did:web:verifier.example"
                },
                "connection_data": null,
                "domain_validation": {
                    "status": "Unknown",
                    "url": "https://verifier.example/",
                    "name": null,
                    "issuance_date": null,
                    "message": null
                },
                "linked_verifiable_presentations": null,
                "ecosystems": null
            }
        }))
        .unwrap();

        let app_state = apply_state_migrations(app_state_object, 1).unwrap();
        let app_state_value = serde_json::to_value(&app_state).unwrap();

        assert_eq!(app_state_value["version"], 3);
        let connection = &app_state_value["connections"][0];
        assert_eq!(connection["key"], json!({ "did": "did:web:issuer.example" }));
        assert_eq!(
            connection["proofs"],
            json!([{ "identity": "did:web:issuer.example", "method": "migrated" }])
        );
        assert!(connection.get("did").is_none());
        let client_metadata = &app_state_value["current_user_prompt"]["client_metadata"];
        assert_eq!(
            client_metadata["proofs"],
            json!([{ "identity": "did:web:verifier.example", "method": "migrated" }])
        );
        assert!(client_metadata.get("client_id").is_none());
    }

    #[test]
    fn entity_identifiers_are_kept_when_migrating_to_v2() {
        let connection = |did: Option<&str>, entity_id: &str| {
            let mut connection = json!({
                "id": entity_id,
                "name": "Party",
                "url": "https://agent.example",
                "entity_id": entity_id,
                "verified": false,
                "first_interacted": "2026-01-01T00:00:00Z",
                "last_interacted": "2026-01-01T00:00:00Z"
            });
            if let Some(did) = did {
                connection["did"] = json!(did);
            }
            connection
        };
        let app_state_object: Map<String, Value> = serde_json::from_value(json!({
            "version": 1,
            "connections": [
                // A tenant of a multi-tenant agent (ADR 0006).
                connection(Some("did:web:agent.example"), "https://agent.example/tenants/a"),
                // A verifier identified by its Entity Identifier (ADR 0007).
                connection(None, "https://verifier.example"),
            ],
            "current_user_prompt": {
                "type": "accept-connection",
                "client_metadata": {
                    "client_name": "Verifier",
                    "logo_uri": null,
                    "connection_url": "https://verifier.example",
                    "redirect_uri": null,
                    "entity_id": "https://verifier.example",
                    "identified_by_entity_id": true
                },
                "connection_data": null,
                "domain_validation": { "status": "Success", "url": "https://verifier.example/" }
            }
        }))
        .unwrap();

        let app_state = apply_state_migrations(app_state_object, 1).unwrap();
        let app_state_value = serde_json::to_value(&app_state).unwrap();

        let tenant = &app_state_value["connections"][0];
        assert_eq!(tenant["key"], json!({ "did": "did:web:agent.example" }));
        assert_eq!(
            tenant["proofs"],
            json!([{ "identity": "did:web:agent.example", "method": "migrated" }])
        );
        assert_eq!(tenant["entity_id"], "https://agent.example/tenants/a");
        let verifier = &app_state_value["connections"][1];
        assert_eq!(verifier["key"], json!({ "entity_id": "https://verifier.example" }));
        assert_eq!(
            verifier["proofs"],
            json!([{ "identity": "openid_federation:https://verifier.example", "method": "migrated" }])
        );
        assert_eq!(verifier["entity_id"], "https://verifier.example");
        let client_metadata = &app_state_value["current_user_prompt"]["client_metadata"];
        assert_eq!(
            client_metadata["proofs"],
            json!([{ "identity": "openid_federation:https://verifier.example", "method": "migrated" }])
        );
        assert!(client_metadata.get("identified_by_entity_id").is_none());
        assert_eq!(client_metadata["entity_id"], "https://verifier.example");
    }

    #[test]
    fn a_pending_party_without_a_did_has_no_proofs_after_migrating_to_v2() {
        let app_state_object: Map<String, Value> = serde_json::from_value(json!({
            "version": 1,
            "current_user_prompt": {
                "type": "accept-connection",
                "client_metadata": {
                    "client_name": "Issuer",
                    "logo_uri": null,
                    "connection_url": "https://issuer.example",
                    "redirect_uri": null,
                    "client_id": null
                },
                "connection_data": null,
                "domain_validation": { "status": "Unknown", "url": "https://issuer.example/" }
            }
        }))
        .unwrap();

        let app_state = apply_state_migrations(app_state_object, 1).unwrap();
        let app_state_value = serde_json::to_value(&app_state).unwrap();

        assert_eq!(
            app_state_value["current_user_prompt"]["client_metadata"]["proofs"],
            json!([])
        );
    }

    #[test]
    fn a_new_state_is_of_the_current_version_and_loads_without_migrating() {
        use crate::state::{trust_anchors::TrustAnchors, APP_STATE_VERSION};

        let state = AppState {
            trust_anchors: TrustAnchors::default().with_curated(),
            ..AppState::default()
        };
        assert_eq!(state.version, APP_STATE_VERSION);

        // As `persistence::load_state` reads it: the version of the file decides which migrations run.
        let saved = serde_json::to_value(&state).unwrap();
        assert_eq!(saved["version"], APP_STATE_VERSION);
    }

    #[test]
    fn trust_anchors_of_version_3_in_a_state_saved_without_its_version_are_kept() {
        let app_state_object: Map<String, Value> = serde_json::from_value(json!({
            "version": 2,
            "trust_anchors": { "anchors": [] }
        }))
        .unwrap();

        let app_state = apply_state_migrations(app_state_object, 2).unwrap();

        assert_eq!(app_state.version, 3);
        assert_eq!(app_state.trust_anchors, Default::default());
    }

    #[test]
    fn test_migrate_v2_to_v3() {
        use crate::state::trust_anchors::tests::root_der;
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let root = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            STANDARD.encode(root_der())
        );
        let app_state_object: Map<String, Value> = serde_json::from_value(json!({
            "version": 2,
            "trust_lists": [{
                "id": "b01f4a74-3005-4749-a030-c5444bc4dab5",
                "display_name": "Impierce Demos",
                "entries": ["https://ngdil.com"]
            }],
            "trust_anchors": [root, "not a certificate"]
        }))
        .unwrap();

        let app_state = apply_state_migrations(app_state_object, 2).unwrap();
        let app_state_value = serde_json::to_value(&app_state).unwrap();

        assert_eq!(app_state_value["version"], 3);
        assert!(app_state_value.get("trust_lists").is_none());
        let anchors = &app_state.trust_anchors.anchors;
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].name, "x509-limbo-root");
        assert_eq!(anchors[0].source, TrustAnchorSource::Added { url: None });
        assert!(anchors[0].enabled);
        assert_eq!(app_state.trust_anchors.enabled().len(), 1);
    }
}
