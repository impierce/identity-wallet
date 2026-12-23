# X.509 Verifier fixtures

Test PKI for Verifiers with an `x509_san_dns:` Client Identifier, copied from openid4vc
(`siopv2/tests/x509`, made by its `generate.sh`). No key here is used anywhere else.

- `root.pem`: the trust anchor; `other-root.pem`: a root nothing here chains to
- `intermediate.pem`: issued by `root.pem`, issues the leaves
- `leaf.pem`/`leaf.key`: `DNS:verifier.example`, `DNS:alt.example`
- `leaf-expired.*`: as `leaf`, expired in 2021
- `leaf-wildcard.*`: `DNS:*.example.com` only
