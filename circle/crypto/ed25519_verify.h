#ifndef OCTRA_ED25519_VERIFY_H
#define OCTRA_ED25519_VERIFY_H

#include <stddef.h>
#include <stdint.h>

/*
 * Detached strict RFC 8032 / libsodium 1.0.23 Ref10 Ed25519 verification.
 * Returns 0 on valid signature, -1 otherwise.
 * Rejects non-canonical scalars, non-canonical public keys, invalid points,
 * and small-order R or public-key points (strict !ED25519_COMPAT policy).
 */
int octra_ed25519_verify_detached(const uint8_t sig[64],
                                  const uint8_t *msg,
                                  uint64_t msg_len,
                                  const uint8_t pk[32]);

#endif
