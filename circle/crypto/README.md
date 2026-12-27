# Circle Cryptography (`circle/crypto/`)

Owner-signed write intents (`OSW1`) inside the freestanding `wasm32` Circle
engine are verified using verbatim detached Ed25519 Ref10 (`fe_25_5`) and
SHA-512 sources vendored from **libsodium `1.0.23-RELEASE`** (ISC License):

- Upstream tarball: `libsodium-1.0.23.tar.gz`
- Tarball SHA-256: `7a43b97568d3a6b6dbfe1ccef8f13a7a0a04d8ec06499c0353014d5bfe47adf4`
- Per-file verbatim SHA-256 inventory: `circle/crypto/libsodium-1.0.23/PROVENANCE.json`
- Freestanding glue (no cryptographic primitives): `circle/crypto/ed25519_freestanding.c` and `circle/crypto/ed25519_verify.h`

## Verification Acceptance Policy

`octra_ed25519_verify_detached` calls libsodium's strict detached verifier
(`crypto_sign_ed25519_verify_detached` with `ED25519_COMPAT` **undefined**):

- Pure Ed25519 over SHA-512 (RFC 8032 §5.1.7).
- Rejects non-canonical scalars (`S >= L`), non-canonical public-key encodings,
  invalid curve points, and small-order `R` or public-key points (including the
  identity point).
- Uses combined Straus double-scalar verification (`ge25519_double_scalarmult_vartime`)
  on `fe_25_5` limbs, keeping verification under ~1.1M WASM fuel with zero new
  host imports.
