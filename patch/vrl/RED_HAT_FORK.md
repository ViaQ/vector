# Red Hat fork notes

This directory is a vendored fork of the upstream [`vrl`](
https://crates.io/crates/vrl) crate, version **0.31.0**, patched in via
`[patch.crates-io]` in the repo root `Cargo.toml`. It follows the same
convention as the other crates under `patch/` (`openssl`, `hyper`,
`rustls-webpki-0.102`, `google-cloud-auth`): a full copy of the upstream
crate source with a small, targeted set of changes layered on top.

## Why this fork exists

Jira: [LOG-10744](https://redhat.atlassian.net/browse/LOG-10744)

check-payload (the FIPS compliance scanner used by Konflux/Conforma) flags
`/usr/bin/vector` in the `ocp-logging` build:

```
rust binary uses bundled crypto that is not an attested FIPS-certified module (ring)
```

This finding only became *live* after fixing a separate, earlier finding for
`aws-lc` (see `patch/google-cloud-auth/RED_HAT_FORK.md`). Before that fix,
`ring` was already present in the dependency graph (and already flagged by
`cargo tree`/`cargo deny`), but its code was never actually executed at
runtime — `aws-lc-rs` was `rustls`'s compile-time-selected default crypto
provider, so every plain `reqwest::Client` in the binary used it, and
`ring`'s own routines were dead code the linker stripped. Once `aws-lc-rs`
was removed, `ring` became the only crypto backend left for several
dependencies, so it started being genuinely exercised — and its symbols
started showing up in the final binary.

Most of the `ring` dependency paths (AWS SDK's `sso` feature, `tonic`'s own
TLS feature, `vector-api-client`'s WebSocket TLS backend) were fixed directly
in the parent repo — see the `fix(fips): remove ring from the ocp-logging
build` commit, backported from
[ViaQ/vector#327](https://github.com/ViaQ/vector/pull/327) /
[LOG-10689](https://redhat.atlassian.net/browse/LOG-10689) (the `v0.47.0-rh`
equivalent). One path couldn't be fixed that way: `vrl`'s own stdlib
functions.

`vrl`'s `http_request`, `dns_lookup`, and `reverse_dns` functions (gated by
its `enable_network_functions` feature) let a `remap` transform make real
outbound network calls. `vrl`'s `Cargo.toml` hardcodes the `reqwest`
dependency backing them to the `rustls-tls-native-roots` feature, which
requires `ring`. This capability is compiled into *every* vector build
unconditionally: `enable_network_functions` is pulled in by `vrl`'s `stdlib`
feature, which is in turn pulled in by `vrl`'s `cli` feature — and `cli` is
requested unconditionally in the parent repo's root `Cargo.toml` (it backs
the always-on, non-feature-gated `vector vrl` CLI subcommand wired into
`src/cli.rs`). There is no Cargo-level way to request `cli` without also
getting `enable_network_functions`, and no way to override a feature a
dependency (`vrl`) requests of *its own* dependency (`reqwest`) from outside
that crate — Cargo features are additive and owned by the crate that
declares them. The only way to change it is to patch `vrl` itself.

Dropping `enable_network_functions` (and therefore `http_request`/
`dns_lookup`/`reverse_dns`) entirely was not an option: these are real,
documented, user-facing VRL stdlib functions, not dead code — the same
reasoning that ruled out dropping GCP Workload Identity Federation support
in `patch/google-cloud-auth`.

## What changed vs. upstream 0.31.0

Diff against the pristine crate (`cargo:vrl@0.31.0`): **one file**,
`Cargo.toml`. No `.rs` source file is modified.

- Added an empty `[workspace]` table at the top. This keeps the crate out of
  the parent repo's Cargo workspace (it's only ever consumed via
  `[patch.crates-io]`, never as a workspace member) while still letting
  `cargo test` run standalone from this directory — see "How to verify"
  below.
- `[dependencies.reqwest]` features: replaced `"rustls-tls-native-roots"`
  with `"native-tls"`. This resolves through the parent repo's `reqwest`
  dependency (feature-unified across the whole workspace) to use
  `native-tls` (system OpenSSL on Linux, via this fork's patched `openssl`
  crate) instead of `rustls` + `ring`.

`http_request.rs` (the only function that actually builds a `reqwest`
client) constructs it with plain `Client::builder()...build()` and never
calls `.use_rustls_tls()`/`.use_native_tls()` explicitly, so it picks up
whichever TLS backend is compiled in — no source change was needed to make
it use `native-tls` instead of `rustls`/`ring`.

## How to verify

This crate isn't a member of the parent repo's Cargo workspace, so
`cargo test --workspace` at the repo root never touches it. To validate
changes here, run its test suite standalone:

```sh
cd patch/vrl
cargo test --lib --features "stdlib,cli,test,test_framework,arbitrary" -- --test-threads=1
```

At the time of this fork, this passes 1790/1791 tests; the 1 failure
(`stdlib::parse_json::tests::parse_json_invalid_utf8_json_lossy_arg_false`)
is a **pre-existing upstream test fragility** against newer `serde_json`
versions (an error-message column-number changed between `serde_json`
1.0.149 and 1.0.154), reproduced identically against an unmodified copy of
the crate from crates.io — not caused by this fork.

The `http_request`/`dns_lookup`/`reverse_dns` functions specifically
(including a real HTTP GET against a live test server) can be run in
isolation:

```sh
cd patch/vrl
cargo test --lib --features "stdlib,test" -- http_request dns_lookup reverse_dns --test-threads=1
```

For the actual FIPS evidence, build the real `ocp-logging` binary and
either:

- `cargo tree -i ring` from the repo root — should report "nothing to
  print" (no package in the graph at all, not just none reachable from
  normal/build deps).
- Run `check-payload scan local` against a built image (or an unpacked
  image tree with only `/usr/bin/vector` swapped for an A/B comparison) —
  see LOG-10744 for the exact methodology used.

## Updating to a newer upstream `vrl` version

1. Diff this directory against the new upstream release to see what else
   changed upstream in the meantime (`diff -ru <new-upstream-src>
   patch/vrl`, after mentally subtracting the two changes listed above).
2. Re-check whether `enable_network_functions`'s `[dependencies.reqwest]`
   block still hardcodes a `rustls-tls-*` feature, and re-apply the same
   `native-tls` swap if so. If upstream has changed how the TLS backend is
   selected (e.g. made it configurable, or dropped the hard-coded feature),
   re-evaluate whether this patch is still needed at all.
3. Re-check that `http_request.rs` (or wherever the HTTP client is built)
   still doesn't explicitly force a rustls-based backend via
   `.use_rustls_tls()` or similar.
4. Re-run the verification steps above, including the standalone test suite
   and a real `cargo tree -i ring`/check-payload check from the repo root.
5. Update this file's "version 0.31.0" references and the diff summary
   above.
