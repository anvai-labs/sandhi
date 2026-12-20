# OIDC RSA advisory applicability

Assessment date: 2026-11-13. Reassessment required before 2026-11-18, on dependency
or adapter drift, or before introducing another RSA/OIDC consumer. This is an
explicit non-applicability assessment, not a fix for the dependency vulnerability.

[RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071.html) remains
unpatched in the locked rsa 0.9.10. RustSec lists >=0.10.0 as patched,
which is outside openidconnect 4.1.0's RSA dependency range. Its private-key timing
attack does not apply to the reviewed production operation:

1. Sandhi's auth adapter calls `openidconnect` 4.1.0 ID-token verification.
2. That library's `core/crypto.rs::verify_rsa_signature` constructs `RsaPublicKey`
   from the public JWKS modulus/exponent and invokes public-key verification.
3. rsa's `pkcs1v15::verify` uses public exponentiation. No production private RSA
   key, private signing/decryption, JWE or client assertion is used by this path.
4. Private RSA operations in `auth/tests.rs` belong to the `cfg(test)` mock IdP
   and use a committed, public, disposable fixture key. They are not a deployed
   signing authority or a confidentiality boundary.

An independent adversarial review checked these call paths and the normal
dependency graph. The [machine-readable record](oidc-rsa-advisory.json) pins the
reviewed packages/checksums and auth adapter. `scripts/check-oidc-advisory.py` runs
before cargo-deny in CI, rejects expiry, dependency route/version/checksum changes,
adapter changes and ordinary new use sites, and checks both binding graphs too.
The supplemental source-pattern check is not a formal call-graph proof. Changes
to build-time code generation or operation reachability require fresh review.
Do not regenerate the record mechanically to make a failed check pass.

The post-0.8.0 scoped diagnostics amendment was independently reassessed before
updating the adapter fingerprint. Its changes affect subject authorization and
session permission projection only. ID-token verification, production public-key
RSA operations, test-only private signing and dependency manifests/locks are
unchanged. The existing expiry remains 2026-10-22; it was not extended.

`deny.toml` exempts only this RSA advisory. The sibling
[crypto-bigint assessment](oidc-crypto-bigint-advisory.md) records dependency
remediation and no longer carries an ignore.
Every other vulnerability and yanked-crate failure remains fatal. A patched maintained
dependency should replace this exception when available. Replacing the OIDC protocol
library with custom claim
orchestration was rejected for this increment because it introduces new
security-sensitive logic without removing an exercised private-key operation.

Run the paired checks locally:

```sh
python3 scripts/check-oidc-advisory.py
cargo deny --locked --all-features --config deny.toml check advisories
cargo deny --locked --all-features --manifest-path bindings/python/Cargo.toml --config deny.toml check advisories
cargo deny --locked --all-features --manifest-path bindings/node/Cargo.toml --config deny.toml check advisories
```

The subscription-gateway amendment was independently reassessed on 2026-09-28.
Group authorization, authenticated UserInfo, delegated keys, policy identity
projection, and the scoped large-error lint annotation introduce no production
private RSA operations. Review traced both PKCS#1 and PSS verification through
`openidconnect` to `RsaPublicKey` and public exponentiation. Locked, offline,
all-feature dependency graphs retain the sole production route
`sandhi-proxy -> openidconnect -> rsa`; neither binding graph includes RSA.
The adapter fingerprint now binds this amendment. The expiry remains 2026-10-22.

The TD-0025 access-helper extraction was independently reassessed on 2026-10-11.
`auth.rs` is byte-identical after substituting `operator::constant_time_eq` with
`access::constant_time_eq`; the comparison implementation and all authentication
call sites are unchanged. Manifests, lockfiles and ordinary RSA/OIDC use sites are
unchanged, so the refactor introduces no private-key operation or new dependency
route. The fingerprint binds that scoped change; the expiry remains 2026-10-22.
This is neither a vulnerability fix nor an expanded advisory exemption.

The record window lapsed on 2026-10-22 with no advisory-relevant change and was
re-dated on 2026-10-25 after independent verification: the adapter checksum
still binds `auth.rs`, the openidconnect 4.0.1 / rsa 0.9.10 lock checksums and
`deny.toml`'s RSA exemption are unchanged since the 2026-10-11 assessment, and the intervening
tree churn is confined to the 0.14.0 workspace version bumps, a
rustls 0.23.45→0.23.46 bump, and crates unrelated to the RSA/OIDC path. The
review window now runs to 2026-11-18 (24 days, prior convention). A sibling
assessment for RUSTSEC-2026-0387 (crypto-bigint via p384, same adapter and
threat model) lives in [oidc-crypto-bigint-advisory.md](oidc-crypto-bigint-advisory.md).

The 2026-11-13 OIDC 4.1.0 candidate review compared upstream RSA verification
operations with 4.0.1. The public-key-only production operation and unchanged
auth adapter remain the basis of the scoped exception; this dependency update
does not remediate RSA. The record now binds the new OIDC checksum and retains
the existing 2026-11-18 deadline. Independent exact-source review and security
CI remain required before adoption.

The postrelease integration binds this review to the exact adapter with the explicit resource-audience selector. This changes introspection audience matching only; independent combined-source reassessment is required before adoption.


The 2026-11-15 model-budget amendment was independently reassessed. Its adapter changes are confined to grant-template validation, fixed/model scope separation, delegated model canonicalization, and budget-scope propagation. Production token exchange, ID-token verification, introspection authentication, JWKS/public-key operations, private signing/decryption, JWE/client assertions, manifests, and lockfiles are unchanged. The adapter fingerprint is updated; the existing 2026-11-18 deadline and advisory status are unchanged.

The record window lapsed on 2026-11-18 with no advisory-relevant change and was re-dated on 2026-11-18 after drift verification: the intervening tree churn is confined to the 0.20.0/0.21.0 workspace version bumps in the root and binding lockfiles, `auth.rs`, `deny.toml` and the check script have no commits in the window, and all recorded package versions and checksums match the current root lockfile byte-for-byte. The review window now runs to 2026-12-12 (24 days, prior convention).

The record window lapsed on 2026-12-12 with no advisory-relevant change and was re-dated on 2026-12-19 after drift verification: `auth.rs` (adapter SHA-256 unchanged), `deny.toml` and the check script have no commits since the 2026-11-18 re-date (#490). Intervening root-lockfile churn (the optional Postgres store's `sqlx` graph, dependabot patch bumps and the 0.22-0.27 workspace version bumps) adds no RSA, OIDC or crypto-bigint consumer: `scripts/check-oidc-advisory.py` passes its `--all-features` graph checks for the proxy and both binding workspaces, and all recorded package versions and checksums match the current lockfile. `openidconnect` 4.1.0 remains the latest release and still requires `rsa` 0.9, so no upgrade remediation is available yet. The review window now runs to 2027-01-12 (24 days, prior convention).
