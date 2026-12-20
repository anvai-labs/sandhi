# ADR-0051: Hybrid post-quantum key exchange through one TLS provider

- **Status:** Source candidate for the next release.
- **Owner:** TLS configuration in `sandhi-providers` (`tls.rs`) and the proxy's listener (`TlsConfig` in `sandhi-proxy/src/lib.rs`).
- **Supersedes:** The provider choice TD-0017 left to Cargo features, which resolved to `ring`.
- **Context:** On 2 December 2026 the NSA advised owners, operators and vendors of National Security Systems to accelerate their move to post-quantum cryptography (Cybersecurity Advisory PP-26-4956, "Immediate Actions to Push Toward Post-Quantum"), after AI companies disclosed "recent discoveries that impact the security of some cryptographic systems currently in use". The details are not public. Separately, rustls 0.23.48 deprecated `ring::default_provider` with the note "no support for post-quantum algorithms".

## Decision

1. **Every Sandhi TLS connection uses the `aws-lc-rs` crypto provider, and it is the only provider compiled.** Its key-exchange groups, in preference order, are `X25519MLKEM768`, P-384, X25519 and P-256. `X25519MLKEM768` is a hybrid: a classical X25519 exchange combined with ML-KEM (FIPS 203). A peer that offers it gets a post-quantum handshake. A peer that does not picks one of the classical groups offered after it (P-384, X25519 or P-256); which one is the peer's choice. The listener, as a server, picks the best-ranked group the client offers.
2. **Outbound clients name the provider explicitly.** `sandhi_providers::tls` builds each `rustls::ClientConfig` and hands it to reqwest with `use_preconfigured_tls`. reqwest 0.12 takes whichever provider the embedding application installed process-wide and otherwise falls back to `ring`; it does not choose one from Cargo features. No Sandhi code installs a process-wide default, so an application embedding Sandhi keeps its own choice for its own connections.
3. **The listener names the same provider.** It already selected a provider locally instead of relying on crate features. Only the provider changes.
4. **Trust rules are unchanged.** A client trusts the platform store plus Mozilla's bundled roots, or exactly the certificates a provider `ca_file` names, which replaces them. An OIDC or remote-policy `ca_file` joins the platform store. A remote-policy client certificate is accepted in the same PEM shapes as before.
5. **`ring` is no longer a rustls provider in any build.** No dependency graph enables rustls's `ring` feature and nothing in a production graph depends on `ring`. The `ring` that remains is test-only: `rcgen`, which signs the test certificates, depends on it. With both providers compiled, rustls refuses to choose one implicitly, and `openidconnect`'s `rustls-tls` feature would bring `ring` back through `oauth2`, so it is off: Sandhi's OIDC client supplies its own HTTP client and needs only the crate's `AsyncHttpClient` trait.

## What was measured

A standalone rustls 0.23.49 client, built once with each provider on the versions Sandhi ships (`aws-lc-rs` 1.18.1, `aws-lc-sys` 0.45.0), completed one TLS 1.3 handshake with each endpoint and read the group both sides negotiated. It sent no request and presented no credential.

| Endpoint | With `ring` | With `aws-lc-rs` |
|---|---|---|
| api.anthropic.com | X25519 | `X25519MLKEM768` |
| api.openai.com | X25519 | `X25519MLKEM768` |
| generativelanguage.googleapis.com | X25519 | `X25519MLKEM768` |
| api.cohere.ai | X25519 | `X25519MLKEM768` |
| api.mistral.ai | X25519 | `X25519MLKEM768` |
| openrouter.ai | X25519 | `X25519MLKEM768` |
| api.x.ai | X25519 | `X25519MLKEM768` |
| api.deepseek.com | secp384r1 | `X25519MLKEM768` |

Every endpoint measured already supports the hybrid group, so the provider was the only thing keeping these connections classical. An endpoint can change its configuration at any time; the tests below assert what Sandhi offers, not what a third party accepts.

The same run also counted the flights the client sent. With `ring` the client leads with a P-384 key share, and seven of the eight endpoints answered with X25519. TLS 1.3 reaches a group the client did not key-share only through a HelloRetryRequest, and the client sent one more flight on each of those seven. With `aws-lc-rs` the leading key share matched at all eight and the client sent one flight fewer, so each new connection to these endpoints saves a round trip.

## What this does not cover

- **Sandhi's own certificates and tokens keep their classical signatures** (RSA, ECDSA, Ed25519). Post-quantum certificates for HTTPS are not yet widely available, and OIDC ID tokens are signed by the identity provider. This record moves key exchange only.
- **TLS 1.2 stays enabled.** It has no post-quantum group, so a TLS 1.2 peer gets a classical handshake. TLS 1.3's downgrade protection keeps a pair that both support 1.3 from being forced to 1.2.
- **Symmetric cryptography and hashes are unchanged** (AES-GCM, SHA-256 and SHA-384).

## Consequences

- **Build requirements grow by a C compiler.** `aws-lc-sys` compiles C on every target. A non-FIPS build needs no CMake, bindgen or Go: it uses the crate's pre-generated bindings. On Windows x86-64 it needs the NASM assembler unless the crate's prebuilt NASM objects are enabled, and the release runners do not ship NASM, so `sandhi-providers` enables the `prebuilt-nasm` feature. Linux x86-64 and aarch64, macOS arm64 and Windows x86-64 all build it in CI.
- **The ClientHello grows.** The first key share is 1,216 bytes instead of 97.
- **Sandhi's clients advertise HTTP/1.1 only.** That is what Sandhi's own builds did before, because no Sandhi feature enables reqwest's `http2`. In a downstream Rust binary that enables it, Sandhi's clients used to offer `h2` as well and no longer do.
- **The verifier accepts a superset of what `ring` accepted.** Everything that verified before still verifies. On top of `ring`'s set, a peer chain may now be signed with ECDSA P-256 or P-384 over SHA-512, with P-521, or with ML-DSA. The cipher suites are the same as `ring`'s. Sandhi's own certificates are unchanged.
- **TLS options on reqwest's builder no longer reach Sandhi's clients.** `add_root_certificate`, `identity` and `tls_built_in_root_certs` configure the configuration reqwest builds for itself. Trust and client certificates go through `sandhi_providers::tls` instead.
- **`reqwest::Client::new()` and a bare `Client::builder()` panic in this dependency graph** ("No provider set"): they fall back to `ring`, which is no longer compiled. `sandhi_providers::tls::platform_client()` is the replacement.
- **A Rust application that depends on `sandhi-providers` no longer gets `ring` from it.** Its own reqwest 0.12 clients need a provider of their own: the `rustls-tls` feature it enables itself, or a process-wide default.
- **Victor needs no code change.** Its provider transport goes through the `sandhi-gateway` wheel, which carries `sandhi-providers`; the next wheel release brings the hybrid group with it.

## Validation

Every test below asserts on the wire or on a finished handshake, not on how a client was constructed.

- **Each production client offers the hybrid group first.** A listener reads the client's first ClientHello and names the groups it offered key shares for. The clients are the production constructors: the default and `ca_file` clients of `sandhi-providers`, and the proxy's OIDC client, remote-policy client, admin client, diagnostic client and webhook client. Reversing the group order at any of those seven call sites makes its test fail. The clients honor the proxy environment. The reader does not try to predict the proxy matcher; a proxy that intercepts surfaces as the reader's reason once its bound passes, naming the proxy as the likely cause.
- **The handshake completes with the hybrid group.** Against a local TLS server with an authority minted at run time: a client built through reqwest on the configuration, with and without a client certificate, and the production listener built from `TlsConfig`, on both sides.
- **Trust.** A `ca_file` client refuses a server signed by another authority; explicit trust is replacement trust even when the platform store would accept; the platform store plus a named certificate accepts either; `Trust::Platform` ignores certificates passed with it; a named anchor that is not a certificate is refused.
- **Client certificates.** One is presented when the peer requires it and its absence is refused. The identity parser reads the PKCS#8, PKCS#1 and SEC1 sections, keeps the last private key in the file, and refuses the other section kinds. Bytes that are not a key of any kind are refused when the key is loaded. So is an EC key behind an `RSA PRIVATE KEY` header. One mismatch is tolerated: an EC key in PKCS#8 form behind an `EC PRIVATE KEY` header still loads.
- **Fallback on the listener.** A client offering only P-384 negotiates `secp384r1`; one offering only X25519 negotiates X25519.
- `cargo test --workspace --locked`, CI's clippy variants, both bindings' suites and the release tests run before merge.
