//! Pure zero-dependency upgrade rollback guard kernel.
//!
//! Shared directly between `src/cli/upgrade.rs` and `formal/kani/`.

/// Inputs required to decide whether an upgrade bundle rollback is safe or requires force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollbackGuardInput {
    /// Bundle schema matches `UPGRADE_BUNDLE_SCHEMA`.
    pub schema_matches: bool,
    /// Live deployed `code_hash` matches bundle `to.code_hash`.
    pub upgraded_hash_matches: bool,
    /// Live `auth.db_id` matches bundle `from.auth.db_id` (or bundle omitted it).
    pub db_id_matches: bool,
    /// Live `auth.owner_pubkey` matches bundle `from.auth.owner_pubkey` (or bundle omitted it).
    pub owner_pubkey_matches: bool,
    /// Explicit `rollback.clean` boolean stored in the bundle, if present.
    pub rollback_clean_flag: Option<bool>,
    /// Pre-upgrade baseline `owner_sequence` stored in `rollback.guard`.
    pub guard_sequence: Option<u64>,
    /// Pre-upgrade baseline `storage_generation` stored in `rollback.guard`.
    pub guard_generation: Option<u64>,
    /// Pre-upgrade `owner_sequence` stored in `/from/auth/owner_sequence`.
    pub from_sequence: Option<u64>,
    /// Pre-upgrade `storage_generation` stored in `/from/storage/generation`.
    pub from_generation: Option<u64>,
    /// Live `owner_sequence` observed on chain.
    pub live_sequence: Option<u64>,
    /// Live `storage_generation` observed on chain.
    pub live_generation: Option<u64>,
}

/// Hard-failure reasons that refuse rollback even with `--force-after-writes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackIdentityError {
    /// Unexpected bundle schema.
    UnexpectedSchema,
    /// Live program hash does not match `to.code_hash`.
    UpgradedHashMismatch,
    /// Live `db_id` does not match bundle `from.auth.db_id`.
    DbIdMismatch,
    /// Live `owner_pubkey` does not match bundle `from.auth.owner_pubkey`.
    OwnerPubkeyMismatch,
}

/// Result of evaluating whether live state has drifted since pre-upgrade baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollbackGuardResult {
    /// True if any write occurred after upgrade (including historical `v0.6.4` bundles).
    pub writes_after_upgrade: bool,
}

const fn optional_eq(a: Option<u64>, b: Option<u64>) -> Option<bool> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x == y),
        _ => None,
    }
}

/// Evaluate upgrade rollback identity fences and post-upgrade write detection.
pub const fn evaluate_rollback_guard_policy(
    input: RollbackGuardInput,
) -> Result<RollbackGuardResult, RollbackIdentityError> {
    if !input.schema_matches {
        return Err(RollbackIdentityError::UnexpectedSchema);
    }
    if !input.upgraded_hash_matches {
        return Err(RollbackIdentityError::UpgradedHashMismatch);
    }
    if !input.db_id_matches {
        return Err(RollbackIdentityError::DbIdMismatch);
    }
    if !input.owner_pubkey_matches {
        return Err(RollbackIdentityError::OwnerPubkeyMismatch);
    }

    let guard_seq_same = matches!(optional_eq(input.live_sequence, input.guard_sequence), Some(true));
    let guard_gen_same = matches!(
        optional_eq(input.live_generation, input.guard_generation),
        Some(true)
    );
    let guard_changed = !guard_seq_same || !guard_gen_same;

    let from_seq_changed = input.from_sequence.is_some()
        && !matches!(optional_eq(input.live_sequence, input.from_sequence), Some(true));
    let from_gen_changed = input.from_generation.is_some()
        && !matches!(
            optional_eq(input.live_generation, input.from_generation),
            Some(true)
        );
    let from_changed = from_seq_changed || from_gen_changed;

    let clean_marked_dirty = matches!(input.rollback_clean_flag, Some(false));

    Ok(RollbackGuardResult {
        writes_after_upgrade: clean_marked_dirty || guard_changed || from_changed,
    })
}

/// Decide whether rollback may proceed given `writes_after_upgrade` and `--force-after-writes`.
pub const fn rollback_permitted(
    eval: Result<RollbackGuardResult, RollbackIdentityError>,
    force_after_writes: bool,
) -> bool {
    match eval {
        Err(_) => false,
        Ok(result) => !result.writes_after_upgrade || force_after_writes,
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_opt_u64() -> Option<u64> {
        if kani::any() {
            Some(kani::any())
        } else {
            None
        }
    }

    fn any_opt_bool() -> Option<bool> {
        match kani::any::<u8>() % 3 {
            0 => None,
            1 => Some(true),
            _ => Some(false),
        }
    }

    #[kani::proof]
    fn prove_rollback_guard_blocks_identity_mismatch_and_post_upgrade_writes() {
        let input = RollbackGuardInput {
            schema_matches: kani::any(),
            upgraded_hash_matches: kani::any(),
            db_id_matches: kani::any(),
            owner_pubkey_matches: kani::any(),
            rollback_clean_flag: any_opt_bool(),
            guard_sequence: any_opt_u64(),
            guard_generation: any_opt_u64(),
            from_sequence: any_opt_u64(),
            from_generation: any_opt_u64(),
            live_sequence: any_opt_u64(),
            live_generation: any_opt_u64(),
        };
        let force: bool = kani::any();

        let eval = evaluate_rollback_guard_policy(input);
        let permitted = rollback_permitted(eval, force);

        // Any identity fence failure ALWAYS blocks rollback, even with --force-after-writes.
        if !input.schema_matches
            || !input.upgraded_hash_matches
            || !input.db_id_matches
            || !input.owner_pubkey_matches
        {
            assert!(eval.is_err());
            assert!(!permitted);
        }

        // Clean rollback (without force) requires exact match on guard AND /from AND not marked dirty.
        if permitted && !force {
            let res = eval.unwrap();
            assert!(!res.writes_after_upgrade);
            assert_ne!(input.rollback_clean_flag, Some(false));
            assert!(input.live_sequence.is_some());
            assert_eq!(input.live_sequence, input.guard_sequence);
            assert!(input.live_generation.is_some());
            assert_eq!(input.live_generation, input.guard_generation);
            if let Some(fs) = input.from_sequence {
                assert_eq!(input.live_sequence, Some(fs));
            }
            if let Some(fg) = input.from_generation {
                assert_eq!(input.live_generation, Some(fg));
            }
        }

        // Historical v0.6.4 bug scenario: guard overwritten to live, but /from preserved pre-upgrade counter.
        if input.schema_matches
            && input.upgraded_hash_matches
            && input.db_id_matches
            && input.owner_pubkey_matches
            && input.from_sequence.is_some()
            && input.live_sequence != input.from_sequence
        {
            assert!(eval.unwrap().writes_after_upgrade);
            if !force {
                assert!(!permitted);
            }
        }

        kani::cover!(permitted && !force);
        kani::cover!(permitted && force && eval.unwrap().writes_after_upgrade);
        kani::cover!(!permitted && force);
        kani::cover!(
            !permitted
                && !force
                && eval.is_ok()
                && input.live_sequence == input.guard_sequence
                && input.from_sequence.is_some()
                && input.live_sequence != input.from_sequence
        );
    }
}
