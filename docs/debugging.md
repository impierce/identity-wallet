# Debugging UniMe

## App state

When running UniMe via `pnpm tauri dev`, the current state of the app will be written to `debug/state.json`. It can be manually inspected or copied to be diffed later against a new state.

In case you prefer to inspect the state update directly on the console, you can set the environment variable `LOG_STATE_UPDATES_TO_CONSOLE=true` in the `unime/.env` file and then restart the app This only works in debug builds. To log full action, credential and protocol payloads as well, set `LOG_FULL_PAYLOADS=true` (also debug builds only).

## Plain http

UniMe sends every request over `https`: a release build refuses an `http` URL, and a redirect to one, before it
connects. That covers issuers, verifiers, status lists, logos and `did:web` documents. A debug build does the same,
unless it is told otherwise:

```sh
UNIME_ALLOW_PLAIN_HTTP=true pnpm tauri dev
```

- Use it for a local issuer or verifier without a certificate, such as UniCore on `http://localhost`. With it, the
  `did:web` documents of `localhost` are fetched over `http` too.
- Set the variable in the environment UniMe is started in, or in `unime/.env`. UniMe logs a warning once when it is on.
- Release builds do not contain this: they are `https` only, whatever the environment says.
- A local server with a certificate from a test CA needs no plain http: see the next section.

## Trusting a test CA

UniMe trusts only the root certificates compiled into it (`webpki-roots`), on every platform. A debug build can trust
more: set `UNIME_EXTRA_CA_CERTS` to the path of a PEM file, and the CA certificates in it are trusted on top of the
built-in ones. This is for local test servers whose certificate comes from a test CA, such as a self-hosted conformance
suite, or for a TLS-inspecting proxy on the development machine.

```sh
UNIME_EXTRA_CA_CERTS=/absolute/path/to/test-ca.pem pnpm tauri dev
```

- The file can hold several certificates. Use an absolute path.
- Set the variable in the environment UniMe is started in, or in `unime/.env`, which is loaded at startup like the other
  debug settings.
- UniMe reads the file once and logs a warning with the number of certificates it gives. A file it cannot read, or one
  without a certificate, is logged as an error and adds nothing. Neither line names the file: check the variable's
  value when it is not found.
- Release builds do not contain this: their roots stay the built-in ones, whatever the environment says.
- It applies to every request UniMe sends, the OpenID4VCI and OpenID4VP requests of the openid4vc library included:
  UniMe gives the library's `Wallet` and `ProviderManager` a client with the same trust anchors
  (`get_openid4vc_http_client`).

## Trusting a test PKI for X.509 identities

Issuers identified by an `x5c` certificate chain, through their `signed_metadata` or the certificate of their
credentials, are verified against the enabled `AppState::trust_anchors`
([ADR 0004](adr/0004-identities-verified-with-did-or-x509.md)). In developer mode, Settings → App → Trust anchors
enables the curated ones and adds a CA certificate from a URL; a profile reset undoes both. A debug build also adds the
CA certificates of the PEM file `UNIME_TRUST_ANCHORS` names, for a test PKI of a local issuer:

```sh
UNIME_TRUST_ANCHORS=/absolute/path/to/test-root.pem pnpm tauri dev
```

- These anchors are separate from `UNIME_EXTRA_CA_CERTS`: one is for TLS, the other for who a party is.
- They are added where the anchors are used and never stored, so they survive a profile reset and leave `state.json`
  alone.
- Each must be a CA certificate (`basicConstraints` `cA`); any other certificate in the file, a self-signed leaf
  among them, is left out, and the log says how many.
- UniMe reads the file once and logs a warning with the number of anchors it gives, or an error without naming the file.
- Release builds do not contain this.
- Verifiers with an `x509_san_dns:` or `x509_hash:` Client Identifier are still refused, with or without anchors:
  their requests are verified once openid4vc can.

## Authorization without the browser

For an offer with the `authorization_code` grant, UniMe pushes the authorization request, opens the authorization
endpoint in the system browser and waits for the `unime://callback` deep link with the code. An automated test can
take the browser's part in a debug build:

```sh
UNIME_DEV_NO_BROWSER=true LOG_FULL_PAYLOADS=true pnpm tauri:mcp
```

- With `UNIME_DEV_NO_BROWSER=true`, UniMe does not open the browser and logs a warning instead.
- With `LOG_FULL_PAYLOADS=true`, the authorization URL is logged at DEBUG (`Authorization URL: …`). Debug builds send
  their logs to the WebView too, where a test reads it.
- The test logs in at that URL and sends the code back as the deep link would: the action
  `[Credential Offer] Code received` with the `code` and `state` of the redirect, and `is_pre_authorized` and
  `is_interactive` both `false` (required, without defaults).
- Release builds ignore it: they always open the browser, whatever the environment says.
