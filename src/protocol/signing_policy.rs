//! Pure zero-dependency transaction signing profile verification kernel.
//!
//! Shared directly between `src/protocol/tx.rs` and `formal/kani/`.

/// Network class for signing-mode enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainClass {
    /// `octra-mainnet`: opening signing is strictly mandatory.
    Mainnet,
    /// Non-mainnet (devnet or explicitly pinned custom network): historical permitted only when `tx_signing` is absent.
    NonMainnet,
}

/// Signing profile reported by `octra_runtimeVersion`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeSigningProfile {
    /// `tx_signing` field is absent from `octra_runtimeVersion`.
    Absent,
    /// `tx_signing` is present with `mode == "opening"` and domain matching the pin.
    OpeningMatchingDomain,
    /// `tx_signing` is present with `mode == "opening"` but a mismatched domain.
    OpeningMismatchedDomain,
    /// `tx_signing` is present with an unsupported mode or non-object shape.
    UnsupportedMode,
}

/// Verified transaction signing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningDecision {
    /// Historical unsigned JSON signing (forbidden on mainnet).
    Historical,
    /// OCE1 opening length-prefixed signing frame.
    Opening,
}

/// Reason a runtime signing profile was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningReject {
    /// RPC reported a different `chain_id` than the pinned chain.
    ChainMismatch,
    /// Mainnet RPC omitted `tx_signing` (historical signing is forbidden on mainnet).
    MainnetRequiresOpening,
    /// RPC `tx_signing` mode or domain did not match the pin.
    ProfileMismatch,
}

/// Pure fail-closed signing policy matching `octra-labs/webcli`'s `tx_format()`.
pub const fn decide_signing_mode(
    chain_class: ChainClass,
    chain_matches: bool,
    profile: RuntimeSigningProfile,
) -> Result<SigningDecision, SigningReject> {
    if !chain_matches {
        return Err(SigningReject::ChainMismatch);
    }
    match profile {
        RuntimeSigningProfile::Absent => match chain_class {
            ChainClass::Mainnet => Err(SigningReject::MainnetRequiresOpening),
            ChainClass::NonMainnet => Ok(SigningDecision::Historical),
        },
        RuntimeSigningProfile::OpeningMatchingDomain => Ok(SigningDecision::Opening),
        RuntimeSigningProfile::OpeningMismatchedDomain | RuntimeSigningProfile::UnsupportedMode => {
            Err(SigningReject::ProfileMismatch)
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_chain_class() -> ChainClass {
        if kani::any() {
            ChainClass::Mainnet
        } else {
            ChainClass::NonMainnet
        }
    }

    fn any_profile() -> RuntimeSigningProfile {
        match kani::any::<u8>() % 4 {
            0 => RuntimeSigningProfile::Absent,
            1 => RuntimeSigningProfile::OpeningMatchingDomain,
            2 => RuntimeSigningProfile::OpeningMismatchedDomain,
            _ => RuntimeSigningProfile::UnsupportedMode,
        }
    }

    #[kani::proof]
    fn prove_signing_policy_fails_closed_for_mainnet_and_mismatches() {
        let class = any_chain_class();
        let chain_matches: bool = kani::any();
        let profile = any_profile();

        let decision = decide_signing_mode(class, chain_matches, profile);

        // Mainnet NEVER allows Historical signing under any combination of inputs.
        if matches!(class, ChainClass::Mainnet) {
            assert_ne!(decision, Ok(SigningDecision::Historical));
        }
        // Chain mismatch ALWAYS fails closed.
        if !chain_matches {
            assert_eq!(decision, Err(SigningReject::ChainMismatch));
        }
        // Non-matching opening domain or unsupported mode ALWAYS fails closed.
        if matches!(
            profile,
            RuntimeSigningProfile::OpeningMismatchedDomain | RuntimeSigningProfile::UnsupportedMode
        ) {
            assert!(decision.is_err());
        }
        // Historical is only ever returned on non-mainnet when chain matches and tx_signing is absent.
        if decision == Ok(SigningDecision::Historical) {
            assert!(chain_matches);
            assert_eq!(class, ChainClass::NonMainnet);
            assert_eq!(profile, RuntimeSigningProfile::Absent);
        }

        kani::cover!(decision == Ok(SigningDecision::Opening) && class == ChainClass::Mainnet);
        kani::cover!(decision == Ok(SigningDecision::Historical));
        kani::cover!(decision == Err(SigningReject::MainnetRequiresOpening));
        kani::cover!(decision == Err(SigningReject::ChainMismatch));
        kani::cover!(decision == Err(SigningReject::ProfileMismatch));
    }
}
