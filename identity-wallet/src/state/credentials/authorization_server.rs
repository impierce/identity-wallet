use crate::error::AppError;

use oid4vci::credential_issuer::credential_issuer_metadata::CredentialIssuerMetadata;
use url::Url;

/// The authorization server UniMe uses for an offer of `credential_issuer_url`: the one the offer names (`specified`),
/// or else the first of the issuer metadata's `authorization_servers`. Without `authorization_servers`, the credential
/// issuer is its own authorization server (OID4VCI 1.0, `authorization_servers` of the Credential Issuer Metadata), so an offer cannot name another: anyone can
/// write an offer naming a verified issuer, and the authorization server gets the codes and presentations of the flow.
pub fn select_authorization_server(
    specified: Option<&Url>,
    credential_issuer_metadata: &CredentialIssuerMetadata,
    credential_issuer_url: &Url,
) -> Result<Url, AppError> {
    let allowed = match credential_issuer_metadata.authorization_servers.as_slice() {
        [] => std::slice::from_ref(credential_issuer_url),
        authorization_servers => authorization_servers,
    };
    match specified {
        Some(specified) if !allowed.contains(specified) => Err(AppError::UntrustedError(format!(
            "The authorization server {specified} of the offer is not one of the credential issuer"
        ))),
        Some(specified) => Ok(specified.clone()),
        None => Ok(allowed[0].clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        value.parse().unwrap()
    }

    fn metadata(authorization_servers: &[&str]) -> CredentialIssuerMetadata {
        CredentialIssuerMetadata {
            authorization_servers: authorization_servers.iter().map(|server| url(server)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn without_authorization_servers_the_credential_issuer_is_its_own() {
        let issuer = url("https://issuer.example");
        let none = metadata(&[]);

        assert_eq!(select_authorization_server(None, &none, &issuer).unwrap(), issuer);
        assert_eq!(
            select_authorization_server(Some(&issuer), &none, &issuer).unwrap(),
            issuer
        );
        // An offer naming a verified issuer cannot send its flow to a server of its own choosing.
        let error = select_authorization_server(Some(&url("https://attacker.example")), &none, &issuer).unwrap_err();
        assert!(matches!(error, AppError::UntrustedError(_)), "{error:?}");
    }

    #[test]
    fn an_offer_chooses_among_the_authorization_servers_of_the_metadata() {
        let issuer = url("https://issuer.example");
        let listed = metadata(&["https://as1.example", "https://as2.example"]);

        assert_eq!(
            select_authorization_server(None, &listed, &issuer).unwrap(),
            url("https://as1.example")
        );
        assert_eq!(
            select_authorization_server(Some(&url("https://as2.example")), &listed, &issuer).unwrap(),
            url("https://as2.example")
        );
        for unlisted in ["https://attacker.example", "https://issuer.example"] {
            let error = select_authorization_server(Some(&url(unlisted)), &listed, &issuer).unwrap_err();
            assert!(matches!(error, AppError::UntrustedError(_)), "{unlisted}: {error:?}");
        }
    }
}
