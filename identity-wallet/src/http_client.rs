use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;
use identity_kit::methods::web::{HttpError, HttpResponse};
use openid_federation::{FederationError, FederationResult, HttpClient};
use reqwest::{Client, Url};
use reqwest_middleware::{ClientBuilder, ClientWithMiddleware};
use reqwest_retry::{policies::ExponentialBackoff, RetryError, RetryTransientMiddleware};
use std::sync::OnceLock;
use tokio::sync::OnceCell;

use crate::error::AppError;
use crate::state::core_utils::tls_config;

static HTTP_CLIENT: OnceCell<ClientWithMiddleware> = OnceCell::const_new();
static OPENID4VC_HTTP_CLIENT: OnceLock<Client> = OnceLock::new();
static PUBLIC_DESTINATION_HTTP_CLIENT: OnceCell<Client> = OnceCell::const_new();

/// The environment variable that lets a debug build send requests over plain `http`.
#[cfg(debug_assertions)]
pub const PLAIN_HTTP_VARIABLE: &str = "UNIME_ALLOW_PLAIN_HTTP";

/// Whether the wallet may send a request over plain `http`.
///
/// A release build never does: "Communication with the Credential Endpoint MUST utilize TLS" (OpenID4VCI 1.0,
/// Section 8), as with the Credential Issuer Metadata (Section 12.2.2), and a presentation sent in the clear can be
/// read on the way. A debug build does when `UNIME_ALLOW_PLAIN_HTTP=true` is set, for a local issuer or verifier
/// without a certificate; a release build has no code that reads the variable. Tests always may, for `wiremock`.
pub fn plain_http_allowed() -> bool {
    if cfg!(any(test, feature = "test_utils")) {
        return true;
    }
    #[cfg(debug_assertions)]
    {
        static ALLOWED: OnceLock<bool> = OnceLock::new();
        *ALLOWED.get_or_init(|| {
            let allowed = std::env::var(PLAIN_HTTP_VARIABLE).is_ok_and(|value| value == "true");
            if allowed {
                log::warn!("Debug build: requests over plain http are allowed ({PLAIN_HTTP_VARIABLE}=true)");
            }
            allowed
        })
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

/// The builder of every HTTP client of the wallet: the pinned trust anchors of [`tls_config`], and `https` only
/// unless `plain_http` (see [`plain_http_allowed`]). A client refuses a plain `http` URL, and a redirect to one,
/// before it connects.
fn http_client_builder(plain_http: bool) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .use_preconfigured_tls(tls_config())
        .https_only(!plain_http)
}

pub fn get_http_client_builder() -> reqwest::ClientBuilder {
    http_client_builder(plain_http_allowed()).timeout(std::time::Duration::from_secs(5))
}

/// Returns the globally shared client the oid4vc `Wallet` and `ProviderManager` send their requests with, so these
/// follow the trust anchors of [`tls_config`] like every other request of the app (#746). Their own default client
/// trusts the operating system's store instead.
///
/// It has no timeout for a whole request, like that default client: the library retries a request that times out,
/// and a slow token or credential request must not be sent twice. The time limit of an action bounds the request.
///
/// The library sends these requests to URLs a remote party supplies (a credential offer, an authorization request,
/// metadata), so the client has the guards of the public-destination client: it follows no redirect and connects
/// only to public addresses, see [`openid4vc_http_client_builder`].
pub fn get_openid4vc_http_client() -> Client {
    OPENID4VC_HTTP_CLIENT
        .get_or_init(|| {
            // No `Client::new()` fallback: it drops the pinned `webpki-roots` anchors (#746).
            openid4vc_http_client_builder(private_destinations_allowed(), env_proxy_hosts())
                .build()
                .expect("HTTP client with pinned roots could not be built")
        })
        .clone()
}

/// The builder of [`get_openid4vc_http_client`]:
/// - **No redirect is followed**, as by the library's own default client: a redirect could lead a request, and what it
///   carries, to an address the remote party's URL never named.
/// - **Public addresses only** for host names, see [`PublicAddressResolver`]; `allow_private` lifts that, and
///   `proxy_hosts` names the proxies exempt from it.
///
/// An IP literal never reaches a resolver, so a URL with a private IP address is not refused here.
fn openid4vc_http_client_builder(allow_private: bool, proxy_hosts: Vec<String>) -> reqwest::ClientBuilder {
    http_client_builder(plain_http_allowed())
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(PublicAddressResolver {
            allow_private,
            proxy_hosts,
        })
}

/// Returns a globally shared HTTP client configured with `webpki-roots` TLS, which retries transient failures up to
/// two times, like the oid4vc `Wallet` client.
///
/// Retries apply to every method, so a request that is not idempotent may reach the server more than once.
pub async fn get_http_client() -> ClientWithMiddleware {
    HTTP_CLIENT
        .get_or_init(|| async {
            // No `Client::new()` fallback: it drops the pinned `webpki-roots` anchors (#746).
            let client = get_http_client_builder()
                .build()
                .expect("HTTP client with pinned roots could not be built");
            let retry_policy = ExponentialBackoff::builder().build_with_max_retries(2);
            ClientBuilder::new(client)
                .with(RetryTransientMiddleware::new_with_policy(retry_policy))
                .build()
        })
        .await
        .clone()
}

/// The error of a failed [`get_http_client`] request, with the `reqwest::Error` at its root where there is one.
///
/// The retry middleware wraps every error, which hides the `reqwest::Error` from `downcast` and from the error chain
/// that [`ErrorCause`](crate::user_error::ErrorCause) searches.
pub fn request_error(err: reqwest_middleware::Error) -> anyhow::Error {
    match err {
        reqwest_middleware::Error::Reqwest(err) => anyhow::Error::new(err),
        reqwest_middleware::Error::Middleware(err) => match err.downcast::<RetryError>() {
            Ok(RetryError::WithRetries { err, .. } | RetryError::Error(err)) => request_error(err),
            Err(err) => err,
        },
    }
}

/// Returns a globally shared `reqwest::Client` for requests to remote-supplied URLs, see
/// [`fetch_public_destination`].
///
/// Follows no redirects: [`fetch_public_destination`] follows them by hand so every hop passes
/// [`assert_public_destination`]. A default client would follow ten of them unchecked.
///
/// Connects only to public addresses, see [`PublicAddressResolver`].
async fn get_public_destination_http_client() -> Result<Client, AppError> {
    PUBLIC_DESTINATION_HTTP_CLIENT
        .get_or_try_init(|| async {
            get_http_client_builder()
                .connect_timeout(CONNECT_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(PublicAddressResolver {
                    allow_private: private_destinations_allowed(),
                    proxy_hosts: env_proxy_hosts(),
                })
                .build()
                .map_err(|err| {
                    log::error!("Failed to build reqwest client for remote-supplied URLs: {err}");
                    AppError::DownloadAborted("HTTP client for remote-supplied URLs could not be built")
                })
        })
        .await
        .cloned()
}

const MAX_REDIRECTS: usize = 5;

const NOT_HTTP: &str = "URL scheme is not http(s)";
const NO_HOST: &str = "URL has no host to resolve";
const NON_PUBLIC_ADDRESS: &str = "URL resolves to a non-public address";
const REDIRECT_WITHOUT_LOCATION: &str = "redirect without a usable location";
const REDIRECT_TO_UNPARSEABLE_LOCATION: &str = "redirect to an unparseable location";
const TOO_MANY_REDIRECTS: &str = "too many redirects";
const REDIRECT_TO_ANOTHER_ORIGIN: &str = "redirect to another origin";
const HOST_NOT_RESOLVED: &str = "URL host could not be resolved";

/// Whether [`fetch_public_destination`] failed because it refuses to request the URL, which it keeps refusing, rather
/// than because the destination could not be reached, such as when its host cannot be resolved while offline.
pub fn is_refused_destination(err: &AppError) -> bool {
    matches!(
        err,
        AppError::DownloadAborted(reason) if [
            NOT_HTTP,
            NO_HOST,
            NON_PUBLIC_ADDRESS,
            REDIRECT_WITHOUT_LOCATION,
            REDIRECT_TO_UNPARSEABLE_LOCATION,
            TOO_MANY_REDIRECTS,
            REDIRECT_TO_ANOTHER_ORIGIN,
        ]
        .contains(reason)
    )
}

/// Requests a remote-supplied `url`, following redirects by hand so each hop passes
/// [`assert_public_destination`] first. `reqwest`'s redirect policy is synchronous and cannot resolve a host.
pub async fn fetch_public_destination(url: Url) -> Result<reqwest::Response, AppError> {
    fetch_public_destination_following(url, false).await
}

async fn fetch_public_destination_following(mut url: Url, within_origin: bool) -> Result<reqwest::Response, AppError> {
    let client = get_public_destination_http_client().await?;
    let origin = url.origin();

    for _ in 0..=MAX_REDIRECTS {
        assert_public_destination(&url).await?;

        let response = client.get(url.clone()).send().await?;
        if !response.status().is_redirection() {
            return Ok(response);
        }

        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|location| location.to_str().ok())
            .ok_or(AppError::DownloadAborted(REDIRECT_WITHOUT_LOCATION))?;

        url = url
            .join(location)
            .map_err(|_| AppError::DownloadAborted(REDIRECT_TO_UNPARSEABLE_LOCATION))?;
        if within_origin && url.origin() != origin {
            return Err(AppError::DownloadAborted(REDIRECT_TO_ANOTHER_ORIGIN));
        }
    }

    Err(AppError::DownloadAborted(TOO_MANY_REDIRECTS))
}

/// How long one attempt of a POST to a remote-supplied endpoint may take, answer included. A verifier may check the
/// presentation (signatures, status lists, trust chains) before it answers, so this is longer than the client's limit
/// for a GET.
const POST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long opening a connection to a remote-supplied destination may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause before a POST whose connection could not be opened is sent again.
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// How long [`post_to_public_destination`] may take at most: a first attempt whose connection could not be opened,
/// the pause, and a second attempt. An action that sends such a POST must allow for it in its time limit.
pub const MAX_POST_DURATION: Duration = CONNECT_TIMEOUT
    .saturating_add(CONNECT_RETRY_DELAY)
    .saturating_add(POST_TIMEOUT);

/// Sends `form` as a form POST to a remote-supplied `url`, see [`post_to_public_destination`].
pub async fn post_form_to_public_destination<T: serde::Serialize + ?Sized>(
    url: &Url,
    form: &T,
) -> Result<reqwest::Response, AppError> {
    post_to_public_destination(url, |client| client.post(url.clone()).form(form)).await
}

/// Sends `body`, an `application/x-www-form-urlencoded` form that is already encoded, as a POST to a remote-supplied
/// `url`, see [`post_to_public_destination`].
pub async fn post_encoded_form_to_public_destination(url: &Url, body: String) -> Result<reqwest::Response, AppError> {
    post_to_public_destination(url, |client| {
        client
            .post(url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body.clone())
    })
    .await
}

/// Sends the POST that `request` builds to a remote-supplied `url`, which must pass [`assert_public_destination`].
///
/// - **Sent once.** A POST that went out is not sent again, whatever the answer or when none comes back: the server
///   may have read it. Only a POST whose connection could not be opened is sent once more, after
///   [`CONNECT_RETRY_DELAY`]: nothing of it left the device.
/// - **No redirect is followed.** A redirect is returned as the response.
/// - **Up to [`POST_TIMEOUT`]** for the whole request, and [`CONNECT_TIMEOUT`] to open the connection.
async fn post_to_public_destination(
    url: &Url,
    request: impl Fn(&Client) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, AppError> {
    assert_public_destination(url).await?;
    let client = get_public_destination_http_client().await?;

    match request(&client).timeout(POST_TIMEOUT).send().await {
        Err(error) if error.is_connect() => {
            log::info!(
                "Connection to {} could not be opened, sending again",
                crate::logging::url_host(url)
            );
            tokio::time::sleep(CONNECT_RETRY_DELAY).await;
            Ok(request(&client).timeout(POST_TIMEOUT).send().await?)
        }
        result => Ok(result?),
    }
}

/// The largest error response [`PublicDestinationHttpClient`] reads, as `openid-federation`'s own client does: room for
/// a federation error response, not for an arbitrary error document.
const MAX_ERROR_BODY_SIZE: usize = 64 * 1024;

/// Reads the body of a response with a status other than 2xx, at most [`MAX_ERROR_BODY_SIZE`] bytes.
///
/// `FederationClient` turns the status into an error and reads the federation error response from the body. A longer
/// body, or one that fails to read, yields an empty body, so the status is still reported; a truncated prefix is never
/// returned, since it could still parse as an error response.
async fn read_error_body(response: &mut reqwest::Response) -> String {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_ERROR_BODY_SIZE => body.extend_from_slice(&chunk),
            Ok(Some(_)) | Err(_) => return String::new(),
            Ok(None) => return String::from_utf8_lossy(&body).into_owned(),
        }
    }
}

/// An `openid-federation` HTTP client that only requests public destinations, see [`fetch_public_destination`].
///
/// Entity identifiers, authority hints and federation endpoints all come from remote entity configurations, and the
/// wallet requests them while it builds a connection prompt, before the user has accepted anything.
pub struct PublicDestinationHttpClient;

#[async_trait]
impl HttpClient for PublicDestinationHttpClient {
    async fn get(&self, url: Url) -> FederationResult<openid_federation::HttpResponse> {
        fetch_federation_response(url, false).await
    }
}

/// An `openid-federation` HTTP client for resolving one entity, as [`PublicDestinationHttpClient`], but refusing a
/// redirect to another origin, so an Entity Configuration is the one its Entity Identifier's origin serves. It answers
/// a URL it has fetched with the same response, so every step of one resolution reads the same documents.
#[derive(Default)]
pub struct EntityResolutionHttpClient {
    responses: std::sync::Mutex<std::collections::HashMap<Url, openid_federation::HttpResponse>>,
}

#[async_trait]
impl HttpClient for EntityResolutionHttpClient {
    async fn get(&self, url: Url) -> FederationResult<openid_federation::HttpResponse> {
        if let Some(response) = self
            .responses
            .lock()
            .ok()
            .and_then(|responses| responses.get(&url).cloned())
        {
            return Ok(response);
        }
        let response = fetch_federation_response(url.clone(), true).await?;
        if let Ok(mut responses) = self.responses.lock() {
            responses.entry(url).or_insert_with(|| response.clone());
        }
        Ok(response)
    }
}

async fn fetch_federation_response(url: Url, within_origin: bool) -> FederationResult<openid_federation::HttpResponse> {
    let mut response = fetch_public_destination_following(url.clone(), within_origin)
        .await
        .map_err(|err| match err {
            AppError::DownloadFailed(err) => FederationError::Http(err),
            AppError::DownloadAborted(reason) => {
                FederationError::EntityResolution(format!("Refused to fetch {url}: {reason}"))
            }
            err => FederationError::EntityResolution(format!("Failed to fetch {url}: {err}")),
        })?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = if status.is_success() {
        response.text().await?
    } else {
        read_error_body(&mut response).await
    };

    Ok(openid_federation::HttpResponse::new(
        status.as_u16(),
        content_type,
        body,
    ))
}

/// The largest response [`IdentityKitHttpClient`] reads, as identity-kit's own client does: far above any DID
/// document, DID configuration or linked presentation.
const MAX_DOCUMENT_SIZE: usize = 1 << 20;

/// The HTTP client identity-kit fetches with: `did:web` documents, DID configurations (domain linkage) and linked
/// verifiable presentations. It only requests public destinations, see [`assert_public_destination`].
///
/// Unlike [`fetch_public_destination`] it follows no redirect: identity-kit treats a redirect as a failed fetch, so a
/// document is served at the URL it is asked for.
pub struct IdentityKitHttpClient;

#[async_trait]
impl identity_kit::methods::web::HttpClient for IdentityKitHttpClient {
    async fn get(&self, url: &Url) -> Result<HttpResponse, HttpError> {
        let url = local_development_url(url);
        assert_public_destination(&url).await.map_err(HttpError::new)?;

        let client = get_public_destination_http_client().await.map_err(HttpError::new)?;
        let mut response = client.get(url).send().await.map_err(HttpError::new)?;

        let status = response.status().as_u16();
        let location = response
            .status()
            .is_redirection()
            .then(|| {
                response
                    .headers()
                    .get(reqwest::header::LOCATION)?
                    .to_str()
                    .ok()
                    .map(str::to_owned)
            })
            .flatten();

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(HttpError::new)? {
            if body.len() + chunk.len() > MAX_DOCUMENT_SIZE {
                return Err(HttpError::msg(format!(
                    "response body exceeds {MAX_DOCUMENT_SIZE} bytes"
                )));
            }
            body.extend_from_slice(&chunk);
        }

        let response = HttpResponse::new(status, body);
        Ok(match location {
            Some(location) => response.with_location(location),
            None => response,
        })
    }

    /// identity-kit fetches DID configurations and linked presentations only over `https`, unless the client allows
    /// plain `http`: see [`plain_http_allowed`].
    fn allows_plain_http(&self, _url: &Url) -> bool {
        plain_http_allowed()
    }
}

/// identity-kit fetches every `did:web` document over `https`. Where plain `http` is allowed (see
/// [`plain_http_allowed`]), the documents of `localhost` are fetched over it instead, so the app and its tests can
/// resolve the `did:web` of a local issuer or `wiremock`.
fn local_development_url(url: &Url) -> Url {
    let mut url = url.clone();
    if plain_http_allowed() && url.scheme() == "https" && url.host_str() == Some("localhost") {
        // Switching between the special schemes `https` and `http` cannot fail.
        let _ = url.set_scheme("http");
    }
    url
}

/// Allowed in debug builds so the app and its tests can reach a local issuer or `wiremock`.
fn private_destinations_allowed() -> bool {
    cfg!(debug_assertions)
}

/// Rejects URLs a remote party should not be able to make the wallet request: anything not
/// `http(s)`, and anything resolving to a non-routable address (CWE-918).
///
/// Resolving here cannot bind the address the socket ends up on: a host can resolve to a public address now and to a
/// private one when the client connects (DNS rebinding). The public-destination client therefore checks the addresses
/// again in its resolver, see [`PublicAddressResolver`]. This check stays so that a refused destination is reported as
/// one, see [`is_refused_destination`].
pub async fn assert_public_destination(url: &Url) -> Result<(), AppError> {
    assert_destination(url, private_destinations_allowed()).await
}

/// [`assert_public_destination`], with private addresses allowed or not.
async fn assert_destination(url: &Url, allow_private: bool) -> Result<(), AppError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(AppError::DownloadAborted(NOT_HTTP));
    }

    if allow_private {
        return Ok(());
    }

    // An IP literal is the address itself. Looking it up as a name would fail for an IPv6 literal, which the URL
    // holds in brackets.
    let addresses: Vec<IpAddr> = match url.host() {
        None => return Err(AppError::DownloadAborted(NO_HOST)),
        Some(url::Host::Ipv4(address)) => vec![IpAddr::V4(address)],
        Some(url::Host::Ipv6(address)) => vec![IpAddr::V6(address)],
        Some(url::Host::Domain(domain)) => {
            let port = url.port_or_known_default().unwrap_or(443);
            tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| AppError::DownloadAborted(HOST_NOT_RESOLVED))?
                .map(|address| address.ip())
                .collect()
        }
    };

    if addresses.is_empty() {
        return Err(AppError::DownloadAborted("URL host resolved to no addresses"));
    }

    if let Some(address) = addresses.iter().find(|address| !is_public(address)) {
        // Only the host is logged: the rest of the URL can grant access or carry request parameters.
        log::warn!(
            "Refusing to request {}: {address} is not a public address",
            crate::logging::url_host(url)
        );
        return Err(AppError::DownloadAborted(NON_PUBLIC_ADDRESS));
    }

    Ok(())
}

/// The DNS resolver of the public-destination client: it connects only to the public addresses of a host, so that the
/// addresses [`assert_public_destination`] checked are the kind the connection uses, however the host resolves in
/// between. Debug builds allow private addresses, as [`assert_public_destination`] does.
///
/// An IP literal never reaches a resolver; [`assert_public_destination`] checks it. Through a proxy configured in the
/// environment, the proxy resolves the destination and this resolver is not asked for it.
///
/// reqwest also resolves the proxy's own host through this resolver. The proxy is the user's choice and often runs on
/// the local machine or a private network, so the hosts of the environment's proxies, `proxy_hosts`, are resolved
/// without the filter.
struct PublicAddressResolver {
    allow_private: bool,
    proxy_hosts: Vec<String>,
}

impl reqwest::dns::Resolve for PublicAddressResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let allow_private =
            self.allow_private || self.proxy_hosts.iter().any(|proxy| proxy.eq_ignore_ascii_case(&host));
        Box::pin(async move {
            // The port is replaced by the URL's when connecting.
            let addresses = public_addresses(tokio::net::lookup_host((host.as_str(), 0)).await?, allow_private);
            if addresses.is_empty() {
                log::warn!("Refusing to connect to `{host}`: it resolves to no public address");
                return Err(NON_PUBLIC_ADDRESS.into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The hosts of the proxies reqwest takes from the environment when a client is built: `ALL_PROXY`, `HTTP_PROXY` and
/// `HTTPS_PROXY`, each also in lowercase.
fn env_proxy_hosts() -> Vec<String> {
    proxy_hosts(
        [
            "ALL_PROXY",
            "all_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
        ]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok()),
    )
}

/// The host of each proxy URL in `values`. A value without a scheme is an `http` proxy, as reqwest reads it.
fn proxy_hosts(values: impl IntoIterator<Item = String>) -> Vec<String> {
    values
        .into_iter()
        .filter_map(|value| {
            let value = value.trim();
            let url = if value.contains("://") {
                Url::parse(value)
            } else {
                Url::parse(&format!("http://{value}"))
            };
            Some(url.ok()?.host_str()?.to_owned())
        })
        .collect()
}

/// The public ones of `addresses`, or all of them when private addresses are allowed.
fn public_addresses(addresses: impl IntoIterator<Item = SocketAddr>, allow_private: bool) -> Vec<SocketAddr> {
    addresses
        .into_iter()
        .filter(|address| allow_private || is_public(&address.ip()))
        .collect()
}

/// Whether an address is publicly routable. Spelled out because `IpAddr::is_global` is unstable.
fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_multicast()
                || address.is_unspecified()
                || address.is_documentation()
                // "This network" (0.0.0.0/8).
                || a == 0
                // Carrier-grade NAT (100.64.0.0/10).
                || (a == 100 && (64..128).contains(&b))
                // IETF protocol assignments (192.0.0.0/24).
                || (a == 192 && b == 0 && c == 0)
                // Benchmarking (198.18.0.0/15).
                || (a == 198 && (b == 18 || b == 19))
                // Reserved, including the broadcast address (240.0.0.0/4).
                || a >= 240)
        }
        IpAddr::V6(address) => {
            // An IPv4-mapped address is only as public as the IPv4 address inside it.
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public(&IpAddr::V4(mapped));
            }
            let first = address.segments()[0];
            !(address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                // Unique local addresses (fc00::/7).
                || (first & 0xfe00) == 0xfc00
                // Link-local unicast (fe80::/10).
                || (first & 0xffc0) == 0xfe80
                // Documentation (2001:db8::/32).
                || (first == 0x2001 && address.segments()[1] == 0x0db8))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    fn ip(address: &str) -> IpAddr {
        address.parse().unwrap()
    }

    #[test]
    fn the_resolver_keeps_only_public_addresses() {
        let addresses: Vec<SocketAddr> = [
            "1.1.1.1:0",
            "127.0.0.1:0",
            "10.0.0.1:0",
            "[2606:4700:4700::1111]:0",
            "[::1]:0",
        ]
        .into_iter()
        .map(|address| address.parse().unwrap())
        .collect();

        assert_eq!(
            public_addresses(addresses.clone(), false),
            vec![addresses[0], addresses[3]]
        );
        assert_eq!(public_addresses(addresses.clone(), true), addresses);
        assert!(public_addresses(["127.0.0.1:0".parse().unwrap()], false).is_empty());
    }

    /// The resolver is what the connection uses: with private addresses refused, a host that resolves to one is never
    /// connected to, even when nothing checked the URL before.
    #[tokio::test]
    async fn the_resolver_refuses_to_connect_to_private_addresses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let url = Url::parse(&format!("http://localhost:{}/", server.address().port())).unwrap();
        let client = |allow_private| {
            get_http_client_builder()
                .no_proxy()
                .dns_resolver(PublicAddressResolver {
                    allow_private,
                    proxy_hosts: Vec::new(),
                })
                .build()
                .unwrap()
        };

        assert!(client(false).get(url.clone()).send().await.is_err());
        assert!(client(true).get(url).send().await.unwrap().status().is_success());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_openid4vc_client_connects_only_to_public_addresses() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let url = Url::parse(&format!("http://localhost:{}/", server.address().port())).unwrap();
        let client = |allow_private| {
            openid4vc_http_client_builder(allow_private, Vec::new())
                .no_proxy()
                .build()
                .unwrap()
        };

        assert!(client(false).get(url.clone()).send().await.is_err());
        assert!(client(true).get(url).send().await.unwrap().status().is_success());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_openid4vc_client_follows_no_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/elsewhere"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/elsewhere"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let response = openid4vc_http_client_builder(true, Vec::new())
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("{}/token", server.uri()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status().as_u16(), 307);
    }

    /// reqwest connects to a proxy through the same resolver, so the proxy's own host must not be filtered, even when it
    /// is private. The destination is left to the proxy.
    #[tokio::test]
    async fn the_resolver_lets_the_client_reach_a_private_proxy() {
        let proxy = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://localhost:{}", proxy.address().port());
        let client = |proxy_hosts| {
            get_http_client_builder()
                .proxy(reqwest::Proxy::http(&proxy_url).unwrap())
                .dns_resolver(PublicAddressResolver {
                    allow_private: false,
                    proxy_hosts,
                })
                .build()
                .unwrap()
        };
        let destination = Url::parse("http://destination.example/").unwrap();

        assert!(client(Vec::new()).get(destination.clone()).send().await.is_err());
        let response = client(proxy_hosts([proxy_url.clone()]))
            .get(destination)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(proxy.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn proxy_hosts_are_read_like_reqwest_reads_them() {
        let values = [
            "http://proxy.corp:3128",
            "socks5h://user:secret@socks.corp:1080",
            "localhost:8080",
            " https://Upper.Example/ ",
            "",
        ]
        .map(String::from);

        assert_eq!(
            proxy_hosts(values),
            ["proxy.corp", "socks.corp", "localhost", "upper.example"]
        );
    }

    #[test]
    fn public_addresses_are_accepted() {
        for address in ["1.1.1.1", "93.184.216.34", "2606:4700:4700::1111"] {
            assert!(is_public(&ip(address)), "{address} should be public");
        }
    }

    #[test]
    fn non_routable_addresses_are_rejected() {
        for address in [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "192.0.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.0.1",
        ] {
            assert!(!is_public(&ip(address)), "{address} should not be public");
        }
    }

    #[tokio::test]
    async fn non_http_schemes_are_rejected() {
        let url = Url::parse("file:///etc/passwd").unwrap();
        assert!(assert_public_destination(&url).await.is_err());
    }

    #[tokio::test]
    async fn public_destination_http_client_follows_redirects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/entity-configuration"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/entity-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_string("entity-configuration"))
            .mount(&server)
            .await;

        let url = Url::parse(&format!("{}/moved", server.uri())).unwrap();

        assert_eq!(
            PublicDestinationHttpClient.get(url).await.unwrap().body,
            "entity-configuration"
        );
    }

    #[tokio::test]
    async fn public_destination_http_client_reads_error_bodies_up_to_the_limit() {
        let server = MockServer::start().await;
        let error = r#"{"error":"temporarily_unavailable"}"#;
        Mock::given(method("GET"))
            .and(path("/small"))
            .respond_with(ResponseTemplate::new(503).set_body_string(error))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/large"))
            .respond_with(ResponseTemplate::new(503).set_body_string("x".repeat(MAX_ERROR_BODY_SIZE + 1)))
            .mount(&server)
            .await;

        let small = Url::parse(&format!("{}/small", server.uri())).unwrap();
        let response = PublicDestinationHttpClient.get(small).await.unwrap();
        assert_eq!((response.status, response.body.as_str()), (503, error));

        // Too large: the status is kept, the body dropped rather than collected.
        let large = Url::parse(&format!("{}/large", server.uri())).unwrap();
        let response = PublicDestinationHttpClient.get(large).await.unwrap();
        assert_eq!((response.status, response.body.as_str()), (503, ""));
    }

    #[tokio::test]
    async fn public_destination_http_client_refuses_redirect_loops() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .mount(&server)
            .await;

        let url = Url::parse(&format!("{}/loop", server.uri())).unwrap();

        assert!(PublicDestinationHttpClient.get(url).await.is_err());
    }

    #[tokio::test]
    async fn entity_resolution_http_client_refuses_a_redirect_to_another_origin() {
        let server = MockServer::start().await;
        let other = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/entity-configuration", other.uri()).as_str()),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/entity-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_string("entity-configuration"))
            .mount(&other)
            .await;
        let url = Url::parse(&format!("{}/moved", server.uri())).unwrap();

        let error = EntityResolutionHttpClient::default()
            .get(url.clone())
            .await
            .unwrap_err();

        assert!(error.to_string().contains(REDIRECT_TO_ANOTHER_ORIGIN), "{error}");
        assert_eq!(
            PublicDestinationHttpClient.get(url).await.unwrap().body,
            "entity-configuration"
        );
    }

    #[tokio::test]
    async fn entity_resolution_http_client_follows_a_redirect_within_the_origin_and_fetches_a_url_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/entity-configuration"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/entity-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_string("entity-configuration"))
            .expect(1)
            .mount(&server)
            .await;
        let client = EntityResolutionHttpClient::default();
        let url = Url::parse(&format!("{}/moved", server.uri())).unwrap();

        assert_eq!(client.get(url.clone()).await.unwrap().body, "entity-configuration");
        assert_eq!(client.get(url).await.unwrap().body, "entity-configuration");
    }

    #[tokio::test]
    async fn a_client_without_plain_http_refuses_an_http_url_before_it_connects() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;
        // `wiremock` speaks plain http.
        let url = format!("{}/credential", mock_server.uri());
        assert!(url.starts_with("http://"));

        let error = http_client_builder(false)
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap_err();

        assert!(error.is_builder(), "{error:?}");
        assert!(mock_server.received_requests().await.unwrap().is_empty());

        // With plain http allowed, as in a debug build that opted in, the same request is sent.
        let response = http_client_builder(true)
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn public_destination_http_client_rejects_non_http_schemes() {
        let url = Url::parse("file:///etc/passwd").unwrap();
        assert!(PublicDestinationHttpClient.get(url).await.is_err());
    }

    #[tokio::test]
    async fn an_ip_literal_is_checked_as_the_address_it_is() {
        let destination = |url: &'static str| async move { assert_destination(&Url::parse(url).unwrap(), false).await };

        // No lookup is needed, and an IPv6 literal is not looked up as a name, brackets and all.
        for public in [
            "https://1.1.1.1/response",
            "https://[2606:4700:4700::1111]/response",
            "https://[2606:4700:4700::1111]:8443/response",
        ] {
            assert!(destination(public).await.is_ok(), "{public}");
        }

        for private in [
            "https://127.0.0.1/response",
            "https://10.0.0.1/response",
            "https://[::1]/response",
            "https://[fd00::1]/response",
            "https://[fe80::1]/response",
        ] {
            let refusal = destination(private).await.unwrap_err();
            assert!(
                matches!(refusal, AppError::DownloadAborted(NON_PUBLIC_ADDRESS)),
                "{private}: {refusal:?}"
            );
            assert!(is_refused_destination(&refusal), "{private}");
        }
    }

    #[tokio::test]
    async fn refusals_are_told_apart_from_unreachable_destinations() {
        let file_url = Url::parse("file:///etc/passwd").unwrap();
        assert!(is_refused_destination(
            &fetch_public_destination(file_url).await.unwrap_err()
        ));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/loop"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
            .mount(&server)
            .await;
        let loop_url = Url::parse(&format!("{}/loop", server.uri())).unwrap();
        assert!(is_refused_destination(
            &fetch_public_destination(loop_url).await.unwrap_err()
        ));

        // As while offline, in release builds.
        assert!(!is_refused_destination(&AppError::DownloadAborted(HOST_NOT_RESOLVED)));
    }

    /// A local address nothing listens on, so a connection to it is refused.
    fn closed_address() -> SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    #[tokio::test]
    async fn a_post_is_sent_again_when_its_connection_could_not_be_opened() {
        let address = closed_address();
        let url = Url::parse(&format!("http://{address}/response")).unwrap();

        // The endpoint starts listening after the first attempt was refused, and before the second one.
        let endpoint = tokio::spawn(async move {
            tokio::time::sleep(CONNECT_RETRY_DELAY / 2).await;
            let server = MockServer::builder()
                .listener(std::net::TcpListener::bind(address).unwrap())
                .start()
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let response = post_form_to_public_destination(&url, &[("state", "abc")])
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        // `expect(1)` is verified when the server is dropped.
        drop(endpoint.await.unwrap());
    }

    #[tokio::test]
    async fn a_post_whose_connection_cannot_be_opened_is_tried_twice() {
        let url = Url::parse(&format!("http://{}/response", closed_address())).unwrap();

        let started = std::time::Instant::now();
        assert!(post_form_to_public_destination(&url, &[("state", "abc")])
            .await
            .is_err());
        // The pause before the second attempt shows that there was one.
        assert!(started.elapsed() >= CONNECT_RETRY_DELAY);
    }

    #[tokio::test]
    async fn a_post_that_went_out_is_not_sent_again() {
        // An endpoint that accepts the connection and closes it without an answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/response", listener.local_addr().unwrap())).unwrap();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = connections.clone();
        let endpoint = tokio::spawn(async move {
            loop {
                let (connection, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(connection);
            }
        });

        assert!(post_form_to_public_destination(&url, &[("state", "abc")])
            .await
            .is_err());
        // Long enough for a second attempt to arrive, had there been one.
        tokio::time::sleep(CONNECT_RETRY_DELAY * 2).await;
        endpoint.abort();

        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
