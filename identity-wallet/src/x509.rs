//! Identities verified with X.509 certificate chains, see `docs/adr/0004-identities-verified-with-did-or-x509.md`.

use crate::identity::Identity;
use crate::logging::url_host;
use anyhow::{anyhow, bail, Context as _};
use identity_kit::{
    jose::DefaultVerifier,
    resolver::{JwtValidationOptions, JwtValidator, KeyReference, X509Certificate, X509Resolver},
};
use log::warn;
use oid4vci::credential_format_profiles::CredentialFormats;
use oid4vci::credential_issuer::credential_issuer_metadata::CredentialIssuerMetadata;
use serde_json::{Map, Value};
use url::Url;

/// How far the `exp`, `nbf` and `iat` of a JWT signed under an `x5c` chain may miss the wallet's clock: the clocks of
/// a phone and a server differ by seconds, and a token issued in the same second must not count as issued in the future.
/// The same as the wallet's DID-signed `jwt_vc_json` credentials are checked with (`ensure_not_expired`).
const CLOCK_LEEWAY: std::time::Duration = std::time::Duration::from_secs(60);

/// The options every JWT signed under an `x5c` chain is validated with: identity-kit's defaults, with [`CLOCK_LEEWAY`].
fn validation_options() -> JwtValidationOptions {
    JwtValidationOptions::new().with_leeway(CLOCK_LEEWAY)
}

/// The options a credential signed under an `x5c` chain is validated with: its `exp`, `nbf` and `iat` are judged as on
/// the DID path ([`check_credential_times`]), not here. identity-kit has no switch for its checks of them, so the
/// largest leeway stands in for one: it lets every time pass but an `exp` before about 292 billion years ago. The chain
/// is still validated at the wallet's clock, which the leeway does not touch.
fn credential_validation_options() -> JwtValidationOptions {
    JwtValidationOptions::new().with_leeway(std::time::Duration::MAX)
}

/// Checks the times of a credential with `claims` as a DID-signed credential of its format is checked (ADR 0004): an
/// SD-JWT not at all, its validity is shown, not enforced, when it is stored; a `jwt_vc_json` credential is refused once
/// its `exp` has passed by more than [`CLOCK_LEEWAY`], as `ensure_not_expired` refuses it on the DID path, and its
/// `nbf` and `iat` are not checked.
fn check_credential_times(claims: &identity_kit::jose::JwtClaims, is_sd_jwt: bool) -> anyhow::Result<()> {
    if is_sd_jwt {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    let leeway = CLOCK_LEEWAY.as_secs() as i64;
    if claims.exp.is_some_and(|expired_at| expired_at < now - leeway) {
        bail!("The credential has expired");
    }
    Ok(())
}

/// A resolver that validates `x5c` chains against `trust_anchors`, CA certificates in PEM.
pub(crate) fn resolver(trust_anchors: &[String]) -> anyhow::Result<X509Resolver> {
    X509Resolver::from_pem(&trust_anchors.join("\n")).context("Invalid trust anchor")
}

/// Validates `token`, a compact JWS whose header carries an `x5c` chain, against `trust_anchors`, and returns its leaf
/// certificate and claims. An `iss` claim must be named by the leaf (identity-kit's issuer binding for `x5c`).
async fn validate(
    token: &str,
    trust_anchors: &[String],
    options: &JwtValidationOptions,
) -> anyhow::Result<(X509Certificate, identity_kit::jose::JwtClaims)> {
    let validator = JwtValidator::new(resolver(trust_anchors)?, DefaultVerifier);
    let jwt = validator.validate(token, options).await?;
    let KeyReference::X509Chain(chain) = &jwt.key_reference else {
        bail!("The token is not signed under an `x5c` certificate chain");
    };
    let leaf = X509Certificate::from_der(chain.first().context("Empty `x5c` chain")?)?;
    Ok((leaf, jwt.claims))
}

/// The X.509 identity of the credential issuer `credential_issuer`, verified with its `signed_metadata` (OID4VCI 1.0
/// §11.2.3): a JWT signed under an `x5c` chain that validates against `trust_anchors`, whose `sub` is the credential
/// issuer and whose leaf certificate has the credential issuer's host as a DNS name.
pub async fn credential_issuer_identity(
    signed_metadata: &str,
    credential_issuer: &Url,
    trust_anchors: &[String],
) -> anyhow::Result<Identity> {
    verify_signed_metadata(signed_metadata, credential_issuer, trust_anchors)
        .await
        .map(|(identity, _)| identity)
}

/// The credential issuer metadata of `credential_issuer` from `metadata`, its JSON, with the values of its
/// `signed_metadata` taking precedence over the unsigned ones (OID4VCI 1.0 §11.2.3), when the signed metadata verifies
/// the credential issuer under `trust_anchors` as [`credential_issuer_identity`] does. A signed metadata parameter
/// replaces the unsigned one of the same name; the JWT's own claims (`iss`, `sub`, `iat` and the like) are no metadata.
/// The values are merged before the metadata is parsed, since an issuer that enforces signed metadata leaves its
/// parameters out of the unsigned metadata.
///
/// Without signed metadata or trust anchors, or when the signed metadata does not verify, `metadata` is parsed as it
/// is: its values are then not vouched for by a certificate, and the issuer is verified otherwise, if at all. Signed
/// metadata that verifies but gives no valid metadata is an error: the issuer's certificate vouches for those values,
/// so the unsigned ones are not used in their place.
pub async fn apply_signed_metadata(
    metadata: Map<String, Value>,
    credential_issuer: &Url,
    trust_anchors: &[String],
) -> anyhow::Result<AppliedMetadata> {
    if let Some(signed) = verified_signed_metadata(&metadata, credential_issuer, trust_anchors).await {
        let mut merged = metadata;
        merged.extend(signed);
        let metadata = serde_json::from_value(Value::Object(merged)).with_context(|| InvalidSignedMetadata {
            host: url_host(credential_issuer).to_string(),
        })?;
        return Ok(AppliedMetadata { metadata, signed: true });
    }
    let metadata = serde_json::from_value(Value::Object(metadata))
        .with_context(|| format!("Failed to parse credential issuer metadata of {credential_issuer}"))?;
    Ok(AppliedMetadata {
        metadata,
        signed: false,
    })
}

/// Signed metadata that verifies the credential issuer, but gives no metadata the wallet can use. Unlike metadata that
/// cannot be fetched or read, it refuses the issuer as soon as it is loaded: a certificate vouches for those values.
#[derive(Debug, thiserror::Error)]
#[error("The signed metadata of {host} verifies, but gives no valid credential issuer metadata")]
pub struct InvalidSignedMetadata {
    pub host: String,
}

/// Credential issuer metadata, see [`apply_signed_metadata`].
#[derive(Debug)]
pub struct AppliedMetadata {
    pub metadata: CredentialIssuerMetadata,
    /// Whether the values of a verified `signed_metadata` were applied: its certificate vouches for them.
    pub signed: bool,
}

/// The metadata parameters of the `signed_metadata` of `metadata`, if it verifies `credential_issuer` under
/// `trust_anchors`.
async fn verified_signed_metadata(
    metadata: &Map<String, Value>,
    credential_issuer: &Url,
    trust_anchors: &[String],
) -> Option<Map<String, Value>> {
    let signed_metadata = metadata.get("signed_metadata")?.as_str()?;
    if trust_anchors.is_empty() {
        return None;
    }
    match verify_signed_metadata(signed_metadata, credential_issuer, trust_anchors).await {
        Ok((_, claims)) => Some(claims.additional.into_iter().collect()),
        Err(err) => {
            warn!(
                "The signed metadata of {} is not applied: {err:#}",
                url_host(credential_issuer)
            );
            None
        }
    }
}

/// Validates `signed_metadata` for `credential_issuer` and returns the identity it verifies and its claims.
async fn verify_signed_metadata(
    signed_metadata: &str,
    credential_issuer: &Url,
    trust_anchors: &[String],
) -> anyhow::Result<(Identity, identity_kit::jose::JwtClaims)> {
    let options = validation_options().with_required_claims(["sub", "iat"]);
    let (leaf, claims) = validate(signed_metadata, trust_anchors, &options).await?;

    let subject = claims.sub.as_deref().context("`signed_metadata` has no `sub`")?;
    if Url::parse(subject).ok().as_ref() != Some(credential_issuer) {
        bail!("`signed_metadata` is about another credential issuer");
    }
    Ok((identity_of(&leaf, credential_issuer)?, claims))
}

/// Checks that `credential`, a JWT or an SD-JWT as its configured `format` says, is signed under an `x5c` chain that
/// validates against `trust_anchors` and whose leaf certificate certifies `identity`, the X.509 identity of the
/// issuer's connection.
pub async fn validate_credential(
    credential: &str,
    format: &CredentialFormats,
    identity: &Identity,
    trust_anchors: &[String],
) -> anyhow::Result<()> {
    let Identity::X509 { dns_name } = identity else {
        bail!("The issuer's identity is not verified with an X.509 certificate");
    };
    let (leaf, _) = validate_credential_signature(credential, format, trust_anchors).await?;
    if !has_dns_name(&leaf, dns_name) {
        bail!("The credential is signed by a certificate of another party");
    }
    Ok(())
}

/// The JOSE header of `credential`, a JWT or an SD-JWT, read without verifying anything.
fn unverified_header(credential: &str) -> Option<Map<String, Value>> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let issuer_jwt = credential.split('~').next().unwrap_or(credential);
    issuer_jwt
        .split('.')
        .next()
        .and_then(|header| URL_SAFE_NO_PAD.decode(header).ok())
        .and_then(|header| serde_json::from_slice::<Map<String, Value>>(&header).ok())
}

/// Whether `credential`, a JWT or an SD-JWT, names its issuer's key with an `x5c` certificate chain in its header: a
/// non-empty array. Says nothing about whether the chain is valid.
pub fn is_signed_under_certificate(credential: &str) -> bool {
    unverified_header(credential)
        .and_then(|header| {
            header
                .get("x5c")
                .and_then(Value::as_array)
                .map(|chain| !chain.is_empty())
        })
        .unwrap_or(false)
}

/// Whether `credential`, a JWT or an SD-JWT, names its issuer's key with a DID URL in its `kid` header, absolute or
/// relative (`#...`, relative to an `iss` DID). Says nothing about whether the key exists.
pub fn names_did_key(credential: &str) -> bool {
    unverified_header(credential)
        .and_then(|header| header.get("kid").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|kid| kid.starts_with("did:") || kid.starts_with('#'))
}

/// The X.509 identity of the credential issuer `credential_issuer` that `credential` proves, for an issuer verified
/// neither by a DID document nor by signed metadata (ADR 0004): `credential`, a JWT or an SD-JWT, is signed under an
/// `x5c` chain that validates against `trust_anchors`, whose leaf certificate has the credential issuer's host as a DNS
/// name (SD-JWT VC §3.5, HAIP 1.0).
///
/// A certificate certifies a host, while a credential issuer can be one of several under a path or a port of it. The
/// credential must therefore name `credential_issuer` itself in its `iss`; only an issuer at the origin of its host
/// (`https://<host>`, no path, no port) may leave `iss` out. Otherwise any party serving issuer metadata under a path
/// of a certified host could hand out a credential that host signed for someone else, and be shown as that host.
pub async fn credential_signer_identity(
    credential: &str,
    format: &CredentialFormats,
    credential_issuer: &Url,
    trust_anchors: &[String],
) -> anyhow::Result<Identity> {
    if trust_anchors.is_empty() {
        bail!("The credential is signed under a certificate, but UniMe trusts no certificate authority");
    }
    let (leaf, claims) = validate_credential_signature(credential, format, trust_anchors).await?;
    match claims.iss.as_deref() {
        Some(iss) => {
            if Url::parse(iss).ok().as_ref() != Some(credential_issuer) {
                bail!("The credential's `iss` is not its credential issuer");
            }
        }
        None => {
            let is_origin = matches!(credential_issuer.path(), "" | "/")
                && credential_issuer.port().is_none()
                && credential_issuer.query().is_none();
            if !is_origin {
                bail!("The credential has no `iss`, and its credential issuer is not the origin of its host");
            }
        }
    }
    identity_of(&leaf, credential_issuer)
}

/// Validates the issuer signature of `credential`, a `jwt_vc_json` JWT or an SD-JWT as its configured `format` says
/// (the format, not the string, decides, as on the DID path), under the `x5c` chain of its header against
/// `trust_anchors`, and that every disclosure of an SD-JWT matches a digest of the signed payload. Returns the leaf and
/// the claims of the issuer-signed JWT.
///
/// The SD-JWT errors are reported with a fixed reason: identity-kit's own name the disclosure, a claim value (ADR 0003).
async fn validate_credential_signature(
    credential: &str,
    format: &CredentialFormats,
    trust_anchors: &[String],
) -> anyhow::Result<(X509Certificate, identity_kit::jose::JwtClaims)> {
    let is_sd_jwt = match format {
        CredentialFormats::DcSdJwt(()) | CredentialFormats::VcSdJwt(()) => true,
        CredentialFormats::JwtVcJson(()) => false,
        _ => bail!("The issuer signature of a credential in this format cannot be verified"),
    };
    // The issuer-signed JWT of an SD-JWT is the part before the first disclosure; a JWT is all of it.
    let issuer_jwt = if is_sd_jwt {
        credential.split('~').next().unwrap_or(credential)
    } else {
        credential
    };
    let (leaf, claims) = validate(issuer_jwt, trust_anchors, &credential_validation_options()).await?;
    check_credential_times(&claims, is_sd_jwt)?;
    if is_sd_jwt {
        let sd_jwt =
            identity_kit::sd_jwt_vc::SdJwt::parse(credential).map_err(|_| anyhow!("The credential is no SD-JWT"))?;
        sd_jwt
            .process()
            .map_err(|_| anyhow!("A disclosure of the credential does not match a digest of its signed payload"))?;
    }
    Ok((leaf, claims))
}

/// The X.509 identity `url` has when `leaf` has its host as a DNS name.
fn identity_of(leaf: &X509Certificate, url: &Url) -> anyhow::Result<Identity> {
    let host = match url.host() {
        Some(url::Host::Domain(host)) if url.scheme() == "https" => host.to_ascii_lowercase(),
        _ => bail!("Only an `https` URL with a DNS name can be verified with a certificate"),
    };
    if !has_dns_name(leaf, &host) {
        return Err(anyhow!("The certificate does not name `{host}`"));
    }
    Ok(Identity::X509 { dns_name: host })
}

/// Whether `leaf` has `dns_name` as a DNS name. A wildcard name certifies no particular host here, as in identity-kit's
/// issuer binding.
fn has_dns_name(leaf: &X509Certificate, dns_name: &str) -> bool {
    !dns_name.contains('*') && leaf.dns_names().iter().any(|name| name.eq_ignore_ascii_case(dns_name))
}

/// Extra trust anchors for X.509 identities in debug builds: the PEM certificates in the file `UNIME_TRUST_ANCHORS`
/// names, so a debug build verifies parties certified by a test PKI (a conformance suite's verifier, a test issuer)
/// without a stored anchor, also after its profile is reset. They are added to `AppState::trust_anchors` where it is
/// used, never stored. Never part of a release build, and nothing changes when the variable is not set.
#[cfg(debug_assertions)]
pub mod debug_trust_anchors {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use std::sync::OnceLock;

    /// The environment variable naming a PEM file of trust anchors.
    pub const VARIABLE: &str = "UNIME_TRUST_ANCHORS";

    /// The certificates of the file `UNIME_TRUST_ANCHORS` names, each as PEM. The file is read once, with a warning that
    /// says how many it gives; a file that cannot be read, or that holds no certificate, is reported and gives none. The
    /// path is not logged: it can hold a user or project name.
    pub fn get() -> &'static [String] {
        static ANCHORS: OnceLock<Vec<String>> = OnceLock::new();
        ANCHORS.get_or_init(|| {
            let Ok(path) = std::env::var(VARIABLE) else {
                return Vec::new();
            };
            match std::fs::read(path)
                .map_err(|error| format!("the file cannot be read ({error})"))
                .and_then(|pem| pem_certificates(&pem))
            {
                Ok(certificates) => {
                    // One certificate that is no CA would make every anchor unusable, the stored ones included.
                    let total = certificates.len();
                    let anchors: Vec<String> = certificates
                        .into_iter()
                        .filter(|anchor| identity_kit::resolver::X509Resolver::from_pem(anchor).is_ok())
                        .collect();
                    log::warn!(
                        "Debug build: trusting {} X.509 trust anchor(s) from the file {VARIABLE} names{}",
                        anchors.len(),
                        if anchors.len() < total {
                            format!(" ({} are no CA certificate and are left out)", total - anchors.len())
                        } else {
                            String::new()
                        }
                    );
                    anchors
                }
                Err(error) => {
                    log::error!("{VARIABLE}: {error}; no trust anchor is added");
                    Vec::new()
                }
            }
        })
    }

    /// The certificates of a PEM text, each as PEM of its own, in order; at least one. A broken PEM is reported with a
    /// fixed reason: the parser's own error can repeat what is in the file.
    pub fn pem_certificates(pem: &[u8]) -> Result<Vec<String>, String> {
        let certificates = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "the file is not valid PEM".to_string())?;
        if certificates.is_empty() {
            return Err("no PEM certificate in the file".to_string());
        }
        Ok(certificates
            .iter()
            .map(|certificate| {
                let base64 = STANDARD.encode(certificate.as_ref());
                let lines: Vec<&str> = base64
                    .as_bytes()
                    .chunks(64)
                    .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
                    .collect();
                format!(
                    "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                    lines.join("\n")
                )
            })
            .collect())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const TEST_CA: &str = include_str!("state/core_utils/debug_trust_anchors_test_ca.pem");

        #[test]
        fn each_certificate_of_a_pem_file_is_an_anchor_of_its_own() {
            let pem = format!("{TEST_CA}\n{TEST_CA}");
            let anchors = pem_certificates(pem.as_bytes()).unwrap();
            assert_eq!(anchors.len(), 2);
            for anchor in &anchors {
                identity_kit::resolver::X509Resolver::from_pem(anchor).unwrap();
            }
        }

        #[test]
        fn a_file_without_certificates_gives_none() {
            assert!(pem_certificates(b"").unwrap_err().contains("no PEM certificate"));
            assert!(pem_certificates(b"-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n").is_err());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
    use p256::pkcs8::{EncodePrivateKey as _, LineEnding};
    use serde_json::{json, Value};

    /// The chain of `tests/fixtures/x509-limbo`: a leaf for `example.com` under an intermediate, and its root.
    struct Signer {
        x5c: Vec<String>,
        trust_anchor: String,
        key: EncodingKey,
    }

    fn signer() -> Signer {
        let signer: Value = serde_json::from_str(include_str!("../tests/fixtures/x509-limbo/signer.json")).unwrap();
        let x5c = serde_json::from_value(signer["x5c"].clone()).unwrap();

        let root = STANDARD.decode(signer["trust_anchor"].as_str().unwrap()).unwrap();
        let lines: Vec<String> = STANDARD
            .encode(root)
            .as_bytes()
            .chunks(64)
            .map(|line| String::from_utf8(line.to_vec()).unwrap())
            .collect();
        let trust_anchor = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        );

        let secret_key = p256::SecretKey::from_jwk_str(&signer["private_jwk"].to_string()).unwrap();
        let pem = secret_key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let key = EncodingKey::from_ec_pem(pem.as_bytes()).unwrap();

        Signer { x5c, trust_anchor, key }
    }

    impl Signer {
        fn sign(&self, claims: Value) -> String {
            let mut header = Header::new(Algorithm::ES256);
            header.x5c = Some(self.x5c.clone());
            encode(&header, &claims, &self.key).unwrap()
        }
    }

    /// `claims` as `signed_metadata` of `https://example.com`, and the trust anchor it verifies under.
    pub(crate) fn example_com_signed_metadata(mut claims: Value) -> (String, String) {
        let signer = signer();
        claims["sub"] = json!("https://example.com");
        claims["iat"] = json!(now());
        (signer.sign(claims), signer.trust_anchor)
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp()
    }

    /// The format a credential of these tests is configured with: an SD-JWT when it has a `~`, `jwt_vc_json` otherwise.
    fn format_of(credential: &str) -> CredentialFormats {
        if credential.contains('~') {
            CredentialFormats::VcSdJwt(())
        } else {
            CredentialFormats::JwtVcJson(())
        }
    }

    fn example_com() -> Identity {
        Identity::X509 {
            dns_name: "example.com".to_owned(),
        }
    }

    #[tokio::test]
    async fn signed_metadata_proves_the_credential_issuer() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({ "sub": "https://example.com", "iat": now() }));

        let identity = credential_issuer_identity(
            &signed_metadata,
            &credential_issuer,
            std::slice::from_ref(&signer.trust_anchor),
        )
        .await
        .unwrap();

        assert_eq!(identity, example_com());
        assert_eq!(identity.to_string(), "x509_san_dns:example.com");
    }

    fn unsigned_metadata(signed_metadata: Option<String>) -> Map<String, Value> {
        let mut metadata: Value = json!({
            "credential_issuer": "https://example.com",
            "credential_endpoint": "https://example.com/retired",
            "credential_configurations_supported": {},
            "display": [{ "name": "Unsigned" }]
        });
        if let Some(signed_metadata) = signed_metadata {
            metadata["signed_metadata"] = json!(signed_metadata);
        }
        metadata.as_object().unwrap().clone()
    }

    #[tokio::test]
    async fn signed_metadata_takes_precedence_over_the_unsigned_metadata() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({
            "sub": "https://example.com",
            "iat": now(),
            "credential_endpoint": "https://example.com/credential"
        }));
        let anchors = std::slice::from_ref(&signer.trust_anchor);

        let applied = apply_signed_metadata(unsigned_metadata(Some(signed_metadata)), &credential_issuer, anchors)
            .await
            .unwrap();
        assert!(applied.signed);
        let metadata = applied.metadata;

        assert_eq!(metadata.credential_endpoint.as_str(), "https://example.com/credential");
        // What the signed metadata does not name stays as the unsigned metadata has it.
        assert_eq!(metadata.display.unwrap()[0]["name"], "Unsigned");
    }

    #[tokio::test]
    async fn signed_metadata_supplies_the_parameters_the_unsigned_metadata_leaves_out() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({
            "sub": "https://example.com",
            "iat": now(),
            "credential_endpoint": "https://example.com/credential"
        }));
        let mut metadata = unsigned_metadata(Some(signed_metadata));
        metadata.remove("credential_endpoint");

        let applied = apply_signed_metadata(
            metadata.clone(),
            &credential_issuer,
            std::slice::from_ref(&signer.trust_anchor),
        )
        .await
        .unwrap();
        assert_eq!(
            applied.metadata.credential_endpoint.as_str(),
            "https://example.com/credential"
        );

        // Without the signed values, the metadata is incomplete.
        assert!(apply_signed_metadata(metadata, &credential_issuer, &[]).await.is_err());
    }

    #[tokio::test]
    async fn signed_metadata_that_does_not_verify_is_not_applied() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({
            "sub": "https://other.example",
            "iat": now(),
            "credential_endpoint": "https://example.com/credential"
        }));

        for anchors in [vec![], vec![signer.trust_anchor.clone()]] {
            let metadata = apply_signed_metadata(
                unsigned_metadata(Some(signed_metadata.clone())),
                &credential_issuer,
                &anchors,
            )
            .await
            .unwrap();
            assert!(!metadata.signed);
            assert_eq!(
                metadata.metadata.credential_endpoint.as_str(),
                "https://example.com/retired"
            );
        }
    }

    #[tokio::test]
    async fn signed_metadata_that_verifies_but_gives_no_valid_metadata_is_an_error() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({
            "sub": "https://example.com",
            "iat": now(),
            "credential_endpoint": "not a URL"
        }));
        let metadata = unsigned_metadata(Some(signed_metadata));

        // Not the unsigned `credential_endpoint` in its place.
        assert!(apply_signed_metadata(
            metadata.clone(),
            &credential_issuer,
            std::slice::from_ref(&signer.trust_anchor)
        )
        .await
        .is_err());
        // Without a trust anchor, the signed metadata does not verify and the unsigned metadata is used.
        let unsigned = apply_signed_metadata(metadata, &credential_issuer, &[]).await.unwrap();
        assert_eq!(
            unsigned.metadata.credential_endpoint.as_str(),
            "https://example.com/retired"
        );
    }

    #[tokio::test]
    async fn signed_metadata_proves_nothing_without_a_trust_anchor() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let signed_metadata = signer.sign(json!({ "sub": "https://example.com", "iat": now() }));

        assert!(credential_issuer_identity(&signed_metadata, &credential_issuer, &[])
            .await
            .is_err());
    }

    #[tokio::test]
    async fn signed_metadata_must_be_about_the_credential_issuer_and_named_by_the_certificate() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];

        // About another credential issuer.
        let signed_metadata = signer.sign(json!({ "sub": "https://other.example", "iat": now() }));
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        assert!(
            credential_issuer_identity(&signed_metadata, &credential_issuer, &anchors)
                .await
                .is_err()
        );

        // About a credential issuer the certificate does not name.
        let credential_issuer: Url = "https://other.example".parse().unwrap();
        assert!(
            credential_issuer_identity(&signed_metadata, &credential_issuer, &anchors)
                .await
                .is_err()
        );

        // An `iss` the certificate does not name: a DID is never bound by a certificate.
        let signed_metadata =
            signer.sign(json!({ "iss": "did:web:example.com", "sub": "https://example.com", "iat": now() }));
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        assert!(
            credential_issuer_identity(&signed_metadata, &credential_issuer, &anchors)
                .await
                .is_err()
        );
    }

    /// An SD-JWT signed by `signer` with one disclosure, and the same with a disclosure its payload does not cover.
    fn sd_jwt(signer: &Signer) -> (String, String) {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let disclosure = URL_SAFE_NO_PAD.encode(r#"["salt","given_name","Erika"]"#);
        let digest_hex = sha256::digest(disclosure.as_bytes());
        let digest: Vec<u8> = (0..digest_hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&digest_hex[index..index + 2], 16).unwrap())
            .collect();
        let issuer_jwt = signer.sign(json!({
            "iss": "https://example.com",
            "iat": now(),
            "vct": "urn:example",
            "_sd_alg": "sha-256",
            "_sd": [URL_SAFE_NO_PAD.encode(digest)],
        }));
        let forged = URL_SAFE_NO_PAD.encode(r#"["salt","given_name","Mallory"]"#);
        (format!("{issuer_jwt}~{disclosure}~"), format!("{issuer_jwt}~{forged}~"))
    }

    #[tokio::test]
    async fn credentials_must_be_signed_under_a_certificate_of_the_identity() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];
        let credential = signer.sign(json!({ "iss": "https://example.com", "iat": now(), "vc": {} }));

        validate_credential(&credential, &format_of(&credential), &example_com(), &anchors)
            .await
            .unwrap();

        // An SD-JWT: the issuer-signed JWT, then disclosures, each matching a digest of the signed payload.
        let (sd_jwt, forged) = sd_jwt(&signer);
        validate_credential(&sd_jwt, &format_of(&sd_jwt), &example_com(), &anchors)
            .await
            .unwrap();
        // A disclosure that no digest of the signed payload covers.
        assert!(
            validate_credential(&forged, &format_of(&forged), &example_com(), &anchors)
                .await
                .is_err()
        );

        // Another X.509 identity, a DID identity, no trust anchors, or no chain at all.
        let other = Identity::X509 {
            dns_name: "other.example".to_owned(),
        };
        assert!(
            validate_credential(&credential, &format_of(&credential), &other, &anchors)
                .await
                .is_err()
        );
        let did = Identity::did("did:web:example.com").unwrap();
        assert!(
            validate_credential(&credential, &format_of(&credential), &did, &anchors)
                .await
                .is_err()
        );
        assert!(
            validate_credential(&credential, &format_of(&credential), &example_com(), &[])
                .await
                .is_err()
        );
        let unsigned = encode(&Header::new(Algorithm::ES256), &json!({ "iat": now() }), &signer.key).unwrap();
        assert!(
            validate_credential(&unsigned, &format_of(&unsigned), &example_com(), &anchors)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn an_error_about_a_disclosure_names_no_claim() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];
        let (_, forged) = sd_jwt(&signer);
        let error = validate_credential(&forged, &format_of(&forged), &example_com(), &anchors)
            .await
            .unwrap_err()
            .to_string();
        let disclosure = forged.split('~').nth(1).unwrap();
        assert!(!error.contains(disclosure), "{error}");
        assert!(!error.contains("Mallory"), "{error}");
    }

    #[test]
    fn a_wildcard_name_certifies_no_host() {
        let leaf = X509Certificate::from_der(&STANDARD.decode(&signer().x5c[0]).unwrap()).unwrap();
        assert!(!has_dns_name(&leaf, "*.com"));
        assert!(!has_dns_name(&leaf, "*"));
        assert!(has_dns_name(&leaf, "EXAMPLE.com"));
    }

    #[test]
    fn a_credential_says_whether_it_names_a_did_key() {
        let signer = signer();
        let with_kid = |kid: &str| {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some(kid.to_owned());
            encode(&header, &json!({ "iat": now() }), &signer.key).unwrap()
        };
        assert!(names_did_key(&with_kid("did:jwk:eyJ#0")));
        assert!(names_did_key(&format!("{}~", with_kid("#key-1"))));
        assert!(!names_did_key(&with_kid("https://example.com/key")));
        assert!(!names_did_key(&signer.sign(json!({ "iat": now() }))));
    }

    #[test]
    fn a_credential_says_whether_it_is_signed_under_a_certificate() {
        let signer = signer();
        let credential = signer.sign(json!({ "iat": now() }));
        assert!(is_signed_under_certificate(&credential));
        assert!(is_signed_under_certificate(&format!("{credential}~")));
        let unsigned = encode(&Header::new(Algorithm::ES256), &json!({ "iat": now() }), &signer.key).unwrap();
        assert!(!is_signed_under_certificate(&unsigned));
        for garbage in ["", "~", "!!!.e30.sig", "e30", "bnVsbA.e30.sig"] {
            assert!(!is_signed_under_certificate(garbage), "{garbage}");
        }
        // `x5c` that is no non-empty array: `null`, a string, `[]`.
        for header in [
            r#"{"alg":"ES256","x5c":null}"#,
            r#"{"alg":"ES256","x5c":"abc"}"#,
            r#"{"alg":"ES256","x5c":[]}"#,
        ] {
            let token = format!(
                "{}.e30.sig",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header)
            );
            assert!(!is_signed_under_certificate(&token), "{header}");
        }
    }

    #[tokio::test]
    async fn signed_metadata_tolerates_a_clock_a_few_seconds_off_and_no_more() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let within = CLOCK_LEEWAY.as_secs() as i64 - 5;
        let beyond = CLOCK_LEEWAY.as_secs() as i64 + 5;

        for claims in [
            json!({ "sub": "https://example.com", "iat": now() + within }),
            json!({ "sub": "https://example.com", "iat": now(), "nbf": now() + within }),
            json!({ "sub": "https://example.com", "iat": now() - 3600, "exp": now() - within }),
        ] {
            let signed_metadata = signer.sign(claims.clone());
            let result = credential_issuer_identity(&signed_metadata, &credential_issuer, &anchors).await;
            assert_eq!(result.unwrap(), example_com(), "{claims}");
        }
        for claims in [
            json!({ "sub": "https://example.com", "iat": now() + beyond }),
            json!({ "sub": "https://example.com", "iat": now(), "nbf": now() + beyond }),
            json!({ "sub": "https://example.com", "iat": now() - 3600, "exp": now() - beyond }),
        ] {
            let signed_metadata = signer.sign(claims.clone());
            let result = credential_issuer_identity(&signed_metadata, &credential_issuer, &anchors).await;
            assert!(result.is_err(), "{claims}");
        }
    }

    #[tokio::test]
    async fn a_credential_is_held_to_the_times_a_did_signed_credential_of_its_format_is() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let within = CLOCK_LEEWAY.as_secs() as i64 - 5;
        let beyond = CLOCK_LEEWAY.as_secs() as i64 + 5;
        let a_year = 365 * 24 * 3600;

        // An SD-JWT is stored whatever its times; the wallet shows its validity.
        for claims in [
            json!({ "iat": now() + a_year }),
            json!({ "iat": now(), "nbf": now() + a_year }),
            json!({ "iat": now() - 2 * a_year, "exp": now() - a_year }),
        ] {
            let credential = format!("{}~", signer.sign(claims.clone()));
            let result =
                credential_signer_identity(&credential, &format_of(&credential), &credential_issuer, &anchors).await;
            assert_eq!(result.unwrap(), example_com(), "{claims}");
            validate_credential(&credential, &format_of(&credential), &example_com(), &anchors)
                .await
                .unwrap_or_else(|error| panic!("{claims}: {error:#}"));
        }

        // A `jwt_vc_json` credential is refused once expired beyond the leeway, as `ensure_not_expired` refuses it on the
        // DID path, and its `nbf` and `iat` are not checked.
        for claims in [
            json!({ "iat": now() + a_year }),
            json!({ "iat": now(), "nbf": now() + a_year }),
            json!({ "iat": now() - 3600, "exp": now() - within }),
        ] {
            let credential = signer.sign(claims.clone());
            let result =
                credential_signer_identity(&credential, &format_of(&credential), &credential_issuer, &anchors).await;
            assert_eq!(result.unwrap(), example_com(), "{claims}");
        }
        let expired = signer.sign(json!({ "iat": now() - 3600, "exp": now() - beyond }));
        assert!(
            credential_signer_identity(&expired, &format_of(&expired), &credential_issuer, &anchors)
                .await
                .is_err()
        );
        assert!(
            validate_credential(&expired, &format_of(&expired), &example_com(), &anchors)
                .await
                .is_err()
        );

        // The configured format decides, not a `~` in the string: a `jwt_vc_json` credential with one appended is no
        // SD-JWT, and is refused as on the DID path, expired or not; an SD-JWT without one is no SD-JWT either.
        let jwt_vc_json = CredentialFormats::JwtVcJson(());
        let sd_jwt = CredentialFormats::VcSdJwt(());
        let valid = signer.sign(json!({ "iat": now() }));
        for credential in [format!("{expired}~"), format!("{valid}~")] {
            let result = credential_signer_identity(&credential, &jwt_vc_json, &credential_issuer, &anchors).await;
            assert!(result.is_err(), "{credential}");
            assert!(validate_credential(&credential, &jwt_vc_json, &example_com(), &anchors)
                .await
                .is_err());
        }
        assert!(
            credential_signer_identity(&valid, &sd_jwt, &credential_issuer, &anchors)
                .await
                .is_err()
        );
        let mso_mdoc = CredentialFormats::MsoMdoc(());
        assert!(
            credential_signer_identity(&valid, &mso_mdoc, &credential_issuer, &anchors)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn the_certificate_of_its_credentials_proves_an_issuer() {
        let signer = signer();
        let anchors = [signer.trust_anchor.clone()];
        let credential_issuer: Url = "https://example.com/issuer".parse().unwrap();
        let origin: Url = "https://example.com".parse().unwrap();
        // `iss` `https://example.com`, with a disclosure, and the same with a forged disclosure.
        let (sd_jwt, forged) = sd_jwt(&signer);

        // With the credential issuer as `iss`.
        let with_iss = signer.sign(json!({ "iss": "https://example.com/issuer", "iat": now() }));
        let identity = credential_signer_identity(&with_iss, &format_of(&with_iss), &credential_issuer, &anchors)
            .await
            .unwrap();
        assert_eq!(identity, example_com());
        let identity = credential_signer_identity(&sd_jwt, &format_of(&sd_jwt), &origin, &anchors)
            .await
            .unwrap();
        assert_eq!(identity, example_com());

        // Without an `iss`, only for a credential issuer at the origin of its host.
        let without_iss = signer.sign(json!({ "iat": now(), "vct": "urn:example" }));
        for origin in ["https://example.com", "https://example.com/"] {
            let origin: Url = origin.parse().unwrap();
            let identity = credential_signer_identity(&without_iss, &format_of(&without_iss), &origin, &anchors)
                .await
                .unwrap();
            assert_eq!(identity, example_com());
        }
        for not_origin in [
            "https://example.com/issuer",
            "https://example.com:8443",
            "https://example.com/?tenant=a",
        ] {
            let not_origin: Url = not_origin.parse().unwrap();
            let result =
                credential_signer_identity(&without_iss, &format_of(&without_iss), &not_origin, &anchors).await;
            assert!(result.is_err(), "{not_origin}");
        }

        // Another tenant of the same host, or another port: the replay of a credential the host signed for another
        // credential issuer.
        for other in [
            "https://example.com/other",
            "https://example.com:8443/issuer",
            "https://example.com",
        ] {
            let replayed = signer.sign(json!({ "iss": other, "iat": now() }));
            let result =
                credential_signer_identity(&replayed, &format_of(&replayed), &credential_issuer, &anchors).await;
            assert!(result.is_err(), "{other}");
        }

        // No trust anchor, a disclosure the payload does not cover, another host, a URL that is not `https`, an `iss`
        // the leaf does not name, or no chain at all.
        assert!(credential_signer_identity(&sd_jwt, &format_of(&sd_jwt), &origin, &[])
            .await
            .is_err());
        assert!(
            credential_signer_identity(&forged, &format_of(&forged), &origin, &anchors)
                .await
                .is_err()
        );
        for other in [
            "https://other.example",
            "http://example.com",
            "https://example.com.evil.example",
        ] {
            let other: Url = other.parse().unwrap();
            let result = credential_signer_identity(&without_iss, &format_of(&without_iss), &other, &anchors).await;
            assert!(result.is_err(), "{other}");
        }
        let other_iss = signer.sign(json!({ "iss": "https://other.example", "iat": now() }));
        let other_iss_issuer: Url = "https://other.example".parse().unwrap();
        assert!(
            credential_signer_identity(&other_iss, &format_of(&other_iss), &other_iss_issuer, &anchors)
                .await
                .is_err()
        );
        let did_iss = signer.sign(json!({ "iss": "did:web:example.com", "iat": now() }));
        assert!(
            credential_signer_identity(&did_iss, &format_of(&did_iss), &origin, &anchors)
                .await
                .is_err()
        );
        let unsigned = encode(&Header::new(Algorithm::ES256), &json!({ "iat": now() }), &signer.key).unwrap();
        assert!(
            credential_signer_identity(&unsigned, &format_of(&unsigned), &origin, &anchors)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_credential_signed_under_another_anchor_proves_nothing() {
        let signer = signer();
        let credential_issuer: Url = "https://example.com".parse().unwrap();
        let credential = signer.sign(json!({ "iat": now() }));
        let other_anchor = include_str!("state/core_utils/debug_trust_anchors_test_ca.pem").to_owned();
        assert!(credential_signer_identity(
            &credential,
            &format_of(&credential),
            &credential_issuer,
            &[other_anchor]
        )
        .await
        .is_err());
    }
}
