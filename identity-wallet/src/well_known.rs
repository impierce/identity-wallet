//! Locating `.well-known` resources.
//!
//! Specs disagree on where `.well-known` goes when the base URL has a path of its own. OpenID Connect Discovery
//! appends it (`/tenant/.well-known/x`), RFC 8414 and OpenID4VCI insert it after the host (`/.well-known/x/tenant`),
//! and some deployments only serve it at the host (`/.well-known/x`). UniMe tries all three, in the order of
//! [`well_known_candidates`].

use anyhow::Context as _;
use log::debug;
use oid4vci::credential_issuer::{
    authorization_server_metadata::AuthorizationServerMetadata,
    credential_issuer_identifier::CredentialIssuerIdentifier, credential_issuer_metadata::CredentialIssuerMetadata,
};
use reqwest::{header::ACCEPT, StatusCode};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{Map, Value};
use url::Url;

use crate::http_client::{get_http_client, request_error};
use crate::logging::url_host;
use crate::x509::{apply_signed_metadata, AppliedMetadata, InvalidSignedMetadata};

pub const OPENID_CREDENTIAL_ISSUER: &str = "openid-credential-issuer";
const OAUTH_AUTHORIZATION_SERVER: &str = "oauth-authorization-server";
const OPENID_CONFIGURATION: &str = "openid-configuration";
const DID_JSON: &str = "did.json";

/// Only the `id` is needed. Requiring it makes a JSON body that is not a DID document move on to the next candidate,
/// and count as an unavailable DID document when no candidate serves one.
#[derive(Deserialize)]
struct DidDocumentId {
    id: String,
}

/// The URLs at which the `.well-known/{suffix}` resource of `base` may live, in the order UniMe tries them: appended
/// to the full URL, inserted between the host and the path, and at the host only. The host-only URL is the least
/// specific, since every path on the host shares it, so it comes last.
///
/// The query and fragment of `base` are dropped, and duplicates are removed, so a `base` without a path gives one URL.
pub fn well_known_candidates(base: &Url, suffix: &str) -> Vec<Url> {
    let path = base.path().trim_end_matches('/');
    let paths = [
        format!("{path}/.well-known/{suffix}"),
        format!("/.well-known/{suffix}{path}"),
        format!("/.well-known/{suffix}"),
    ];

    let mut candidates: Vec<Url> = Vec::with_capacity(paths.len());
    for path in paths {
        let mut candidate = base.clone();
        candidate.set_path(&path);
        candidate.set_query(None);
        candidate.set_fragment(None);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Fetches the credential issuer metadata of `credential_issuer`. Metadata naming another Credential Issuer is not
/// used, see [`ensure_credential_issuer`].
pub async fn get_credential_issuer_metadata(
    credential_issuer: &CredentialIssuerIdentifier,
) -> anyhow::Result<CredentialIssuerMetadata> {
    fetch_well_known(
        &credential_issuer.url(),
        &[OPENID_CREDENTIAL_ISSUER],
        "credential issuer metadata",
        |metadata: &CredentialIssuerMetadata| {
            ensure_credential_issuer(Some(metadata.credential_issuer.as_str()), credential_issuer)
        },
    )
    .await
}

/// "If the Credential Issuer metadata contains a credential_issuer parameter that is not identical to the Credential
/// Issuer Identifier, the metadata MUST NOT be used" (OpenID4VCI 1.0, Section 12.2.4). Both are compared as strings,
/// "with no normalization", so `https://issuer.example` and `https://issuer.example/` differ.
fn ensure_credential_issuer(
    credential_issuer: Option<&str>,
    identifier: &CredentialIssuerIdentifier,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        credential_issuer == Some(identifier.as_str()),
        "its credential_issuer {} is not the Credential Issuer Identifier {identifier}",
        credential_issuer.unwrap_or("(none)")
    );
    Ok(())
}

/// Fetches the credential issuer metadata of `credential_issuer`, with the values of its `signed_metadata` taking
/// precedence when it verifies the credential issuer under `trust_anchors` (OID4VCI 1.0 §11.2.3, ADR 0004). Metadata
/// naming another Credential Issuer is not used, before or after the signed values are applied
/// ([`ensure_credential_issuer`]).
pub async fn get_verified_credential_issuer_metadata(
    credential_issuer: &CredentialIssuerIdentifier,
    trust_anchors: &[String],
) -> anyhow::Result<CredentialIssuerMetadata> {
    load_verified_credential_issuer_metadata(credential_issuer, trust_anchors)
        .await
        .map(|applied| applied.metadata)
}

/// [`get_verified_credential_issuer_metadata`] for a prompt shown before the user agrees to anything: `None` when the
/// metadata cannot be fetched or read, since the prompt can do without it. Signed metadata that verifies but gives no
/// valid metadata is an error ([`InvalidSignedMetadata`]), so that the issuer is refused here and not only once the user
/// has accepted.
pub async fn get_credential_issuer_metadata_for_prompt(
    credential_issuer: &CredentialIssuerIdentifier,
    trust_anchors: &[String],
) -> anyhow::Result<Option<CredentialIssuerMetadata>> {
    unless_unavailable(get_verified_credential_issuer_metadata(credential_issuer, trust_anchors).await)
}

/// `None` for every error but [`InvalidSignedMetadata`].
fn unless_unavailable<T>(metadata: anyhow::Result<T>) -> anyhow::Result<Option<T>> {
    match metadata {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.is::<InvalidSignedMetadata>() => Err(error),
        Err(_) => Ok(None),
    }
}

/// [`get_verified_credential_issuer_metadata`], with whether the values of a verified `signed_metadata` were applied.
pub async fn load_verified_credential_issuer_metadata(
    credential_issuer: &CredentialIssuerIdentifier,
    trust_anchors: &[String],
) -> anyhow::Result<AppliedMetadata> {
    let resource = "credential issuer metadata";
    let credential_issuer_url = credential_issuer.url();
    let (metadata, url, status) = fetch_well_known_with(
        &credential_issuer_url,
        &[OPENID_CREDENTIAL_ISSUER],
        resource,
        parse_credential_issuer_metadata,
        |metadata: &Map<String, Value>| {
            ensure_credential_issuer(
                metadata.get("credential_issuer").and_then(Value::as_str),
                credential_issuer,
            )
        },
    )
    .await?;
    apply_fetched_metadata(metadata, &url, status, credential_issuer, trust_anchors).await
}

/// Applies the signed values of `metadata`, served by `url` with `status`, and checks that the result still names
/// `credential_issuer`: unsigned metadata was checked before, so only signed values can change that.
async fn apply_fetched_metadata(
    metadata: Map<String, Value>,
    url: &Url,
    status: StatusCode,
    credential_issuer: &CredentialIssuerIdentifier,
    trust_anchors: &[String],
) -> anyhow::Result<AppliedMetadata> {
    let resource = "credential issuer metadata";
    let credential_issuer_url = credential_issuer.url();
    let applied = apply_signed_metadata(metadata, &credential_issuer_url, trust_anchors)
        .await
        .with_context(|| format!("Failed to parse {resource} from {url} (HTTP {status})"))?;
    ensure_credential_issuer(Some(applied.metadata.credential_issuer.as_str()), credential_issuer)
        .with_context(|| InvalidSignedMetadata {
            host: url_host(&credential_issuer_url).to_string(),
        })
        .with_context(|| format!("The {resource} at {url} is not used"))?;
    Ok(applied)
}

/// The JSON of credential issuer metadata, which must be complete unless it carries `signed_metadata`: an issuer that
/// enforces signed metadata leaves its parameters out of the unsigned metadata (OID4VCI 1.0 §11.2.3).
fn parse_credential_issuer_metadata(text: &str) -> serde_json::Result<Map<String, Value>> {
    let metadata: Map<String, Value> = serde_json::from_str(text)?;
    if !metadata.contains_key("signed_metadata") {
        serde_json::from_value::<CredentialIssuerMetadata>(Value::Object(metadata.clone()))?;
    }
    Ok(metadata)
}

/// Fetches the metadata of `authorization_server_url`. RFC 8414 OAuth metadata is preferred, with an OpenID Provider
/// configuration as the fallback (RFC 8414 section 5).
pub async fn get_authorization_server_metadata(
    authorization_server_url: &Url,
) -> anyhow::Result<AuthorizationServerMetadata> {
    fetch_well_known(
        authorization_server_url,
        &[OAUTH_AUTHORIZATION_SERVER, OPENID_CONFIGURATION],
        "authorization server metadata",
        |_: &AuthorizationServerMetadata| Ok(()),
    )
    .await
}

/// Fetches the `id` of the DID document that `base` publishes at `.well-known/did.json`, trying every candidate URL
/// (see [`well_known_candidates`]) until one serves a DID document. `None` when `base` publishes none: every candidate
/// answers 404 or 410, or a success whose body is not JSON, such as a site's page served for any path.
///
/// Any other answer is an error, since the document may exist but be unavailable: another HTTP error status, such as
/// a 503, or JSON that is no DID document. An issuer must not lose its verification to an outage (ADR 0005). A
/// request that fails outright stops the search, as in [`fetch_well_known`].
pub async fn get_did_document_id(base: &Url) -> anyhow::Result<Option<String>> {
    let client = get_http_client().await;
    let mut unavailable = None;

    for url in well_known_candidates(base, DID_JSON) {
        debug!("Trying DID document at {url}");

        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|err| request_error(err).context(format!("Failed to get DID document from {url}")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|err| anyhow::Error::new(err).context(format!("Failed to read DID document from {url}")))?;

        if matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            debug!("No DID document at {url} (HTTP {status})");
            continue;
        }
        if !status.is_success() {
            debug!("DID document at {url} unavailable (HTTP {status})");
            unavailable.get_or_insert_with(|| {
                anyhow::anyhow!("Failed to get DID document from {url} (HTTP {status}): {text}")
            });
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            debug!("No DID document at {url}: the body is not JSON");
            continue;
        };
        match serde_json::from_value::<DidDocumentId>(json) {
            Ok(did_document) => {
                debug!("Found DID document at {url}");
                return Ok(Some(did_document.id));
            }
            Err(err) => {
                debug!("Unparseable DID document at {url}: {err}");
                unavailable.get_or_insert_with(|| {
                    anyhow::anyhow!("Failed to parse DID document from {url} (HTTP {status}): {err}")
                });
            }
        }
    }

    unavailable.map_or(Ok(None), Err)
}

/// Fetches the `.well-known` resource of `base` and parses it as `T`, trying every candidate URL of each suffix in
/// turn (see [`well_known_candidates`]) until one parses.
///
/// An HTTP error status or an unparseable body moves on to the next candidate: a host may answer any path, such as
/// with a single-page app's `index.html`. A request that fails outright stops the search, because every candidate is
/// on the same host and would fail the same way, each time spending the client's timeout.
///
/// The error messages keep the `(HTTP <status>)` and `Failed to parse` wording that
/// [`ErrorCause`](crate::user_error::ErrorCause) recognises.
/// The first candidate URL that answers with a `T` that `accept` takes; a `T` it refuses counts as not found there.
async fn fetch_well_known<T: DeserializeOwned>(
    base: &Url,
    suffixes: &[&str],
    resource: &str,
    accept: impl Fn(&T) -> anyhow::Result<()>,
) -> anyhow::Result<T> {
    fetch_well_known_with(base, suffixes, resource, |text| serde_json::from_str(text), accept)
        .await
        .map(|(resource_value, _, _)| resource_value)
}

/// [`fetch_well_known`], with `parse` deciding whether a candidate's body is the resource, which is returned with the
/// URL and status it was served with.
async fn fetch_well_known_with<T>(
    base: &Url,
    suffixes: &[&str],
    resource: &str,
    parse: impl Fn(&str) -> serde_json::Result<T>,
    accept: impl Fn(&T) -> anyhow::Result<()>,
) -> anyhow::Result<(T, Url, StatusCode)> {
    let client = get_http_client().await;
    let mut last_error = None;

    for url in suffixes.iter().flat_map(|suffix| well_known_candidates(base, suffix)) {
        debug!("Trying {resource} at {url}");

        // "The Wallet is RECOMMENDED to send an Accept header in the HTTP GET request to indicate the Content Type(s)
        // it supports" (OpenID4VCI 1.0, Section 12.2.2). An issuer that also serves signed metadata
        // (`application/jwt`) may answer 406 to a request that names none.
        let response = client
            .get(url.clone())
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(|err| request_error(err).context(format!("Failed to get {resource} from {url}")))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|err| anyhow::Error::new(err).context(format!("Failed to read {resource} from {url}")))?;

        if !status.is_success() {
            debug!("No {resource} at {url} (HTTP {status})");
            last_error = Some(anyhow::anyhow!(
                "Failed to get {resource} from {url} (HTTP {status}): {text}"
            ));
            continue;
        }

        match parse(&text) {
            Ok(resource_value) => match accept(&resource_value) {
                Ok(()) => {
                    debug!("Found {resource} at {url}");
                    return Ok((resource_value, url, status));
                }
                Err(err) => {
                    debug!("Not using the {resource} at {url}: {err}");
                    last_error = Some(err.context(format!("The {resource} at {url} is not used")));
                }
            },
            Err(err) => {
                debug!("Unparseable {resource} at {url}: {err}");
                last_error = Some(anyhow::anyhow!(
                    "Failed to parse {resource} from {url} (HTTP {status}): {err}"
                ));
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No {resource} URL could be built from {base}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn url(url: &str) -> Url {
        Url::parse(url).unwrap()
    }

    #[test]
    fn credential_issuer_metadata_must_be_complete_unless_it_is_signed() {
        let incomplete =
            json!({ "credential_issuer": "https://example.com", "credential_configurations_supported": {} });
        assert!(parse_credential_issuer_metadata(&incomplete.to_string()).is_err());

        let mut signed = incomplete.clone();
        signed["signed_metadata"] = json!("eyJ...");
        assert_eq!(
            parse_credential_issuer_metadata(&signed.to_string()).unwrap(),
            *signed.as_object().unwrap()
        );
    }

    /// What a prompt gets of metadata of `https://example.com` with `signed` as its signed values.
    async fn for_prompt(signed: Value, trusted: bool) -> anyhow::Result<Option<CredentialIssuerMetadata>> {
        let (signed_metadata, trust_anchor) = crate::x509::tests::example_com_signed_metadata(signed);
        let metadata = json!({
            "credential_issuer": "https://example.com",
            "credential_endpoint": "https://example.com/credential",
            "credential_configurations_supported": {},
            "signed_metadata": signed_metadata
        });
        let trust_anchors = if trusted { vec![trust_anchor] } else { vec![] };
        let applied = apply_fetched_metadata(
            metadata.as_object().unwrap().clone(),
            &url("https://example.com/.well-known/openid-credential-issuer"),
            StatusCode::OK,
            &identifier("https://example.com"),
            &trust_anchors,
        )
        .await;
        unless_unavailable(applied.map(|applied| applied.metadata))
    }

    #[tokio::test]
    async fn a_prompt_refuses_signed_metadata_that_verifies_but_gives_no_valid_metadata() {
        for signed in [
            json!({ "credential_endpoint": "not a URL" }),
            json!({ "credential_issuer": "https://other.example" }),
        ] {
            let error = for_prompt(signed.clone(), true).await.unwrap_err();
            assert!(error.is::<InvalidSignedMetadata>(), "{error:#}");
            assert_eq!(
                crate::user_error::ErrorCause::from_app_error(
                    &crate::error::AppError::GetCredentialIssuerMetadataError(error)
                ),
                crate::user_error::ErrorCause::InvalidResponse
            );
            // Not vouched for by a trusted certificate, the signed values are ignored and the unsigned ones used.
            assert!(for_prompt(signed, false).await.unwrap().is_some());
        }
        let valid = json!({ "credential_endpoint": "https://example.com/signed" });
        assert!(for_prompt(valid, true).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_prompt_does_without_metadata_that_cannot_be_fetched() {
        let server = MockServer::start().await;
        let metadata = get_credential_issuer_metadata_for_prompt(&identifier(&server.uri()), &[]).await;
        assert!(metadata.unwrap().is_none());
    }

    fn identifier(identifier: &str) -> CredentialIssuerIdentifier {
        identifier.parse().unwrap()
    }

    fn strings(urls: Vec<Url>) -> Vec<String> {
        urls.into_iter().map(String::from).collect()
    }

    #[test]
    fn candidates_for_a_url_with_a_path_are_append_then_insert_then_host() {
        assert_eq!(
            strings(well_known_candidates(
                &url("https://issuer.example/tenant/a"),
                OPENID_CREDENTIAL_ISSUER
            )),
            vec![
                "https://issuer.example/tenant/a/.well-known/openid-credential-issuer",
                "https://issuer.example/.well-known/openid-credential-issuer/tenant/a",
                "https://issuer.example/.well-known/openid-credential-issuer",
            ]
        );
    }

    #[test]
    fn a_url_without_a_path_gives_one_candidate() {
        for base in ["https://issuer.example", "https://issuer.example/"] {
            assert_eq!(
                strings(well_known_candidates(&url(base), OPENID_CREDENTIAL_ISSUER)),
                vec!["https://issuer.example/.well-known/openid-credential-issuer"],
                "{base}"
            );
        }
    }

    #[test]
    fn a_trailing_slash_does_not_change_the_candidates() {
        assert_eq!(
            well_known_candidates(&url("https://issuer.example/tenant/"), OPENID_CREDENTIAL_ISSUER),
            well_known_candidates(&url("https://issuer.example/tenant"), OPENID_CREDENTIAL_ISSUER),
        );
    }

    #[test]
    fn port_is_kept_and_query_and_fragment_are_dropped() {
        assert_eq!(
            strings(well_known_candidates(
                &url("http://localhost:3033/oid4vci?x=1#frag"),
                OPENID_CREDENTIAL_ISSUER
            )),
            vec![
                "http://localhost:3033/oid4vci/.well-known/openid-credential-issuer",
                "http://localhost:3033/.well-known/openid-credential-issuer/oid4vci",
                "http://localhost:3033/.well-known/openid-credential-issuer",
            ]
        );
    }

    fn credential_issuer_metadata(credential_issuer: &str) -> serde_json::Value {
        json!({
            "credential_issuer": credential_issuer,
            "credential_endpoint": format!("{credential_issuer}/credential"),
            "credential_configurations_supported": {}
        })
    }

    async fn mount_json(mock_server: &MockServer, at: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(mock_server)
            .await;
    }

    #[tokio::test]
    async fn asks_for_json_so_that_an_issuer_negotiating_the_content_type_answers() {
        let mock_server = MockServer::start().await;
        let issuer = mock_server.uri();
        // An issuer that serves its metadata as JSON or as a signed JWT, and neither to a request that names none.
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-credential-issuer"))
            .and(wiremock::matchers::header("accept", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(credential_issuer_metadata(&issuer)))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-credential-issuer"))
            .respond_with(ResponseTemplate::new(406))
            .with_priority(10)
            .mount(&mock_server)
            .await;

        let metadata = get_credential_issuer_metadata(&identifier(&issuer)).await.unwrap();

        assert_eq!(metadata.credential_issuer, identifier(&issuer));
    }

    #[tokio::test]
    async fn finds_the_issuer_metadata_at_each_position_in_order() {
        for (position, at) in [
            ("append", "/tenant/.well-known/openid-credential-issuer"),
            ("insert", "/.well-known/openid-credential-issuer/tenant"),
            ("host", "/.well-known/openid-credential-issuer"),
        ] {
            let mock_server = MockServer::start().await;
            let issuer = format!("{}/tenant", mock_server.uri());
            mount_json(&mock_server, at, credential_issuer_metadata(&issuer)).await;

            let metadata = get_credential_issuer_metadata(&identifier(&issuer)).await;

            assert!(metadata.is_ok(), "{position}: {metadata:?}");
            let requested: Vec<String> = mock_server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .map(|request| request.url.path().to_string())
                .collect();
            let tried = well_known_candidates(&url(&issuer), OPENID_CREDENTIAL_ISSUER)
                .into_iter()
                .map(|candidate| candidate.path().to_string())
                .take_while(|candidate| candidate != at)
                .chain([at.to_string()])
                .collect::<Vec<_>>();
            assert_eq!(requested, tried, "{position}");
        }
    }

    #[tokio::test]
    async fn the_first_candidate_that_parses_wins() {
        let mock_server = MockServer::start().await;
        let issuer = format!("{}/tenant", mock_server.uri());
        Mock::given(method("GET"))
            .and(path("/tenant/.well-known/openid-credential-issuer"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html><html></html>"))
            .mount(&mock_server)
            .await;
        mount_json(
            &mock_server,
            "/.well-known/openid-credential-issuer/tenant",
            credential_issuer_metadata(&issuer),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-credential-issuer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(credential_issuer_metadata("https://other.example")))
            .expect(0)
            .mount(&mock_server)
            .await;

        let metadata = get_credential_issuer_metadata(&identifier(&issuer)).await.unwrap();

        assert_eq!(metadata.credential_issuer, identifier(&issuer));
    }

    #[tokio::test]
    async fn incomplete_metadata_whose_signed_metadata_is_not_applied_is_an_invalid_response() {
        let mock_server = MockServer::start().await;
        let issuer = mock_server.uri();
        let mut metadata = credential_issuer_metadata(&issuer);
        metadata.as_object_mut().unwrap().remove("credential_endpoint");
        metadata["signed_metadata"] = json!("not.a.jwt");
        mount_json(&mock_server, "/.well-known/openid-credential-issuer", metadata).await;

        let error = get_verified_credential_issuer_metadata(&identifier(&issuer), &[])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("(HTTP 200 OK)"), "{error}");
        assert_eq!(
            crate::user_error::ErrorCause::from_app_error(&crate::error::AppError::GetCredentialIssuerMetadataError(
                error
            )),
            crate::user_error::ErrorCause::InvalidResponse
        );
    }

    #[tokio::test]
    async fn metadata_naming_another_credential_issuer_is_not_used() {
        for verified in [false, true] {
            let mock_server = MockServer::start().await;
            let issuer = mock_server.uri();
            mount_json(
                &mock_server,
                "/.well-known/openid-credential-issuer",
                credential_issuer_metadata("https://other.example"),
            )
            .await;

            let error = load_credential_issuer_metadata(&identifier(&issuer), verified)
                .await
                .unwrap_err();

            assert!(
                format!("{error:#}").contains("is not the Credential Issuer Identifier"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_candidate_naming_another_issuer_is_skipped_for_the_next() {
        for verified in [false, true] {
            let mock_server = MockServer::start().await;
            let issuer = format!("{}/tenant", mock_server.uri());
            // The first candidate tried names another issuer; the second, the specification's location, this one.
            mount_json(
                &mock_server,
                "/tenant/.well-known/openid-credential-issuer",
                credential_issuer_metadata("https://other.example"),
            )
            .await;
            mount_json(
                &mock_server,
                "/.well-known/openid-credential-issuer/tenant",
                credential_issuer_metadata(&issuer),
            )
            .await;

            let metadata = load_credential_issuer_metadata(&identifier(&issuer), verified)
                .await
                .unwrap();

            assert_eq!(metadata.credential_issuer, identifier(&issuer));
        }
    }

    #[tokio::test]
    async fn metadata_naming_the_issuer_with_another_spelling_is_not_used() {
        for verified in [false, true] {
            let mock_server = MockServer::start().await;
            let issuer = mock_server.uri();
            mount_json(
                &mock_server,
                "/.well-known/openid-credential-issuer",
                credential_issuer_metadata(&format!("{issuer}/")),
            )
            .await;

            let error = load_credential_issuer_metadata(&identifier(&issuer), verified)
                .await
                .unwrap_err();

            assert!(
                format!("{error:#}").contains("is not the Credential Issuer Identifier"),
                "{error:#}"
            );
        }
    }

    /// The credential issuer metadata of `issuer`, with [`get_verified_credential_issuer_metadata`] (without trust
    /// anchors) when `verified`, else with [`get_credential_issuer_metadata`].
    async fn load_credential_issuer_metadata(
        issuer: &CredentialIssuerIdentifier,
        verified: bool,
    ) -> anyhow::Result<CredentialIssuerMetadata> {
        if verified {
            get_verified_credential_issuer_metadata(issuer, &[]).await
        } else {
            get_credential_issuer_metadata(issuer).await
        }
    }

    #[tokio::test]
    async fn reports_the_status_of_the_last_candidate_when_none_is_found() {
        let mock_server = MockServer::start().await;
        let issuer = format!("{}/tenant", mock_server.uri());

        let error = get_credential_issuer_metadata(&identifier(&issuer)).await.unwrap_err();

        assert!(error.to_string().contains("(HTTP 404 Not Found)"), "{error}");
        assert!(
            error.to_string().contains(&format!(
                "{}/.well-known/openid-credential-issuer (HTTP 404",
                mock_server.uri()
            )),
            "{error}"
        );
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn an_unreachable_host_stops_at_the_first_candidate() {
        // A port that was free a moment ago. Dropping a `MockServer` does not do: it returns to a pool and keeps
        // listening.
        let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let issuer = format!("http://127.0.0.1:{closed_port}/tenant");

        let error = get_credential_issuer_metadata(&identifier(&issuer)).await.unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Failed to get credential issuer metadata from {issuer}/.well-known/openid-credential-issuer"),
        );
        assert!(error.chain().any(|cause| cause.is::<reqwest::Error>()), "{error:?}");
    }

    #[tokio::test]
    async fn the_did_document_is_found_at_the_host_when_the_issuer_url_has_a_path() {
        let mock_server = MockServer::start().await;
        let issuer = format!("{}/oid4vci/summa", mock_server.uri());
        Mock::given(method("GET"))
            .and(path("/oid4vci/summa/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(404).set_body_string("<!doctype html><html></html>"))
            .mount(&mock_server)
            .await;
        mount_json(
            &mock_server,
            "/.well-known/did.json",
            json!({ "id": "did:web:issuer.example", "verificationMethod": [] }),
        )
        .await;

        let did = get_did_document_id(&url(&issuer)).await.unwrap();

        assert_eq!(did.as_deref(), Some("did:web:issuer.example"));
    }

    #[tokio::test]
    async fn json_without_an_id_is_not_taken_for_a_did_document() {
        let mock_server = MockServer::start().await;
        let issuer = format!("{}/tenant", mock_server.uri());
        Mock::given(method("GET"))
            .and(path("/tenant/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "error": "not_found" })))
            .mount(&mock_server)
            .await;
        mount_json(
            &mock_server,
            "/.well-known/did.json",
            json!({ "id": "did:web:issuer.example" }),
        )
        .await;

        assert_eq!(
            get_did_document_id(&url(&issuer)).await.unwrap().as_deref(),
            Some("did:web:issuer.example")
        );
    }

    #[tokio::test]
    async fn an_issuer_publishes_no_did_document_when_every_candidate_is_missing_or_no_json() {
        let mock_server = MockServer::start().await;
        let issuer = format!("{}/tenant", mock_server.uri());
        Mock::given(method("GET"))
            .and(path("/tenant/.well-known/did.json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html><html></html>"))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/.well-known/did.json/tenant"))
            .respond_with(ResponseTemplate::new(410))
            .mount(&mock_server)
            .await;
        // `/.well-known/did.json` is not mounted: the mock server answers 404.

        assert_eq!(get_did_document_id(&url(&issuer)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_did_document_that_is_unavailable_is_not_taken_for_a_missing_one() {
        for response in [
            ResponseTemplate::new(503),
            ResponseTemplate::new(403),
            ResponseTemplate::new(200).set_body_json(json!({ "error": "not_found" })),
        ] {
            let mock_server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/.well-known/did.json"))
                .respond_with(response)
                .mount(&mock_server)
                .await;

            let error = get_did_document_id(&url(&mock_server.uri())).await.unwrap_err();

            let did_json = format!("DID document from {}/.well-known/did.json (HTTP ", mock_server.uri());
            assert!(error.to_string().contains(&did_json), "{error}");
        }
    }

    #[tokio::test]
    async fn authorization_server_metadata_falls_back_to_openid_configuration_in_every_position() {
        let mock_server = MockServer::start().await;
        let authorization_server = format!("{}/tenant", mock_server.uri());
        mount_json(
            &mock_server,
            "/.well-known/openid-configuration",
            json!({ "issuer": authorization_server, "token_endpoint": format!("{authorization_server}/token") }),
        )
        .await;

        let metadata = get_authorization_server_metadata(&url(&authorization_server)).await;

        assert!(metadata.is_ok(), "{metadata:?}");
        let requested: Vec<String> = mock_server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .map(|request| request.url.path().to_string())
            .collect();
        assert_eq!(
            requested,
            vec![
                "/tenant/.well-known/oauth-authorization-server",
                "/.well-known/oauth-authorization-server/tenant",
                "/.well-known/oauth-authorization-server",
                "/tenant/.well-known/openid-configuration",
                "/.well-known/openid-configuration/tenant",
                "/.well-known/openid-configuration",
            ]
        );
    }
}
