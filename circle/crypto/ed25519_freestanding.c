/*
 * Freestanding wasm32 glue for the vendored libsodium 1.0.23-RELEASE Ref10
 * detached Ed25519 verifier (see circle/crypto/libsodium-1.0.23/PROVENANCE.json).
 *
 * Provenance and modifications (ISC License — see libsodium-1.0.23/LICENSE):
 *   Copyright (c) 2013-2026 Frank Denis <j at pureftpd dot org>
 *   - `_crypto_sign_ed25519_ref10_hinit` adapted verbatim from libsodium 1.0.23
 *     `src/libsodium/crypto_sign/ed25519/ref10/sign.c` (extracting only the
 *     hash-init helper so unused signing code is omitted).
 *   - `sodium_memcmp` and `sodium_is_zero` adapted verbatim from libsodium 1.0.23
 *     `src/libsodium/sodium/utils.c`.
 *   - `sodium_memzero` adapted from `utils.c` to use a freestanding volatile
 *     byte loop (no libc `explicit_bzero` / `memset_s` under `-nostdlib`).
 *   - All field, curve, scalar, SHA-512, and verification code comes verbatim
 *     from `circle/crypto/libsodium-1.0.23/`.
 */

#include <stddef.h>
#include <stdint.h>

#include "crypto_hash_sha512.h"
#include "crypto_sign_ed25519.h"
#include "sign_ed25519_ref10.h"
#include "utils.h"
#include "ed25519_verify.h"

void
_crypto_sign_ed25519_ref10_hinit(crypto_hash_sha512_state *hs, int prehashed)
{
    static const unsigned char DOM2PREFIX[32 + 2] = {
        'S', 'i', 'g', 'E', 'd', '2', '5', '5', '1', '9', ' ',
        'n', 'o', ' ',
        'E', 'd', '2', '5', '5', '1', '9', ' ',
        'c', 'o', 'l', 'l', 'i', 's', 'i', 'o', 'n', 's', 1, 0
    };

    crypto_hash_sha512_init(hs);
    if (prehashed) {
        crypto_hash_sha512_update(hs, DOM2PREFIX, sizeof DOM2PREFIX);
    }
}

void
sodium_memzero(void *const pnt, const size_t len)
{
    volatile unsigned char *volatile p = (volatile unsigned char *volatile) pnt;
    size_t i = 0U;

    while (i < len) {
        p[i++] = 0U;
    }
}

int
sodium_memcmp(const void *const b1_, const void *const b2_, size_t len)
{
    const volatile unsigned char *volatile b1 =
        (const volatile unsigned char *volatile) b1_;
    const volatile unsigned char *volatile b2 =
        (const volatile unsigned char *volatile) b2_;
    size_t        i;
    unsigned char d = (unsigned char) 0U;

    for (i = 0U; i < len; i++) {
        d |= b1[i] ^ b2[i];
    }
    return (1 & ((d - 1) >> 8)) - 1;
}

int
sodium_is_zero(const unsigned char *n, const size_t nlen)
{
    size_t                 i;
    unsigned char          d = 0U;
    volatile unsigned char e;

    for (i = 0U; i < nlen; i++) {
        d |= n[i];
    }
    e = d;
    return 1 & ((e - 1) >> 8);
}

int
octra_ed25519_verify_detached(const uint8_t sig[64],
                              const uint8_t *msg,
                              uint64_t msg_len,
                              const uint8_t pk[32])
{
    return crypto_sign_ed25519_verify_detached(sig, msg, (unsigned long long) msg_len, pk);
}
