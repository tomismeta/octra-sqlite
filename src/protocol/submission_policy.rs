//! Pure zero-dependency submission hash & receipt disposition kernel.
//!
//! Shared directly between `src/client/{results,rpc,write}.rs` and `formal/kani/`.

/// Result of comparing RPC-returned `tx_hash` against locally computed `body_hash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitHashCheck {
    /// RPC omitted or returned an empty `tx_hash`.
    Missing,
    /// RPC returned a non-empty `tx_hash` that disagrees with local `body_hash`.
    Mismatch,
    /// RPC `tx_hash` matches local `body_hash` exactly.
    Matched,
}

/// Verdict on `octra_submit` hash verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitHashVerdict {
    /// Safe to proceed with confirmation / return to caller.
    Accepted,
    /// Fail closed: missing `tx_hash` (never silently skip receipt wait).
    RejectMissing,
    /// Fail closed: `tx_hash` disagrees with local `body_hash`.
    RejectMismatch,
}

/// Evaluate `octra_submit` hash check.
pub const fn evaluate_submit_hash(check: SubmitHashCheck) -> SubmitHashVerdict {
    match check {
        SubmitHashCheck::Missing => SubmitHashVerdict::RejectMissing,
        SubmitHashCheck::Mismatch => SubmitHashVerdict::RejectMismatch,
        SubmitHashCheck::Matched => SubmitHashVerdict::Accepted,
    }
}

/// Circle identity match state inside a `contract_receipt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptCircleMatch {
    /// Receipt did not identify any Circle.
    Missing,
    /// Receipt identified a different Circle than expected.
    Mismatch,
    /// Receipt Circle matches the expected database Circle.
    Matched,
}

/// Raw fields extracted from a `contract_receipt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptDispositionInput {
    /// Circle identity check result.
    pub circle: ReceiptCircleMatch,
    /// Whether `receipt.success == Some(true)`.
    pub success_true: bool,
    /// Whether `receipt.error` is present and non-null.
    pub has_receipt_error: bool,
    /// Whether `receipt.events` contains an `octra.sqlite.error` event.
    pub has_sqlite_error_event: bool,
}

/// Canonical receipt disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptDisposition {
    /// Receipt targets the expected Circle and executed without errors.
    Confirmed,
    /// Receipt Circle identity is missing or targets another Circle.
    TargetMismatch,
    /// Receipt targets the expected Circle but reported execution failure.
    ExecutionFailed,
}

/// Canonical fail-closed receipt disposition decoder.
pub const fn evaluate_receipt_disposition(input: ReceiptDispositionInput) -> ReceiptDisposition {
    if !matches!(input.circle, ReceiptCircleMatch::Matched) {
        return ReceiptDisposition::TargetMismatch;
    }
    if !input.success_true || input.has_receipt_error || input.has_sqlite_error_event {
        return ReceiptDisposition::ExecutionFailed;
    }
    ReceiptDisposition::Confirmed
}

/// Transaction lifecycle status returned by `octra_transaction`.
#[cfg(any(feature = "cli", test, kani))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    /// Not yet settled (`pending`).
    Pending,
    /// Admitted to mempool (`accepted`); NOT confirmed!
    Accepted,
    /// Confirmed in finalized state (`confirmed`).
    Confirmed,
    /// Terminal rejection (`rejected`).
    Rejected,
    /// Terminal failure (`failed`).
    Failed,
    /// Dropped from mempool (`dropped`).
    Dropped,
    /// Unknown or missing status string.
    Unknown,
}

/// Polling action for `wait_for_transaction`.
#[cfg(any(feature = "cli", test, kani))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxWaitAction {
    /// Keep polling until confirmed or deadline expires.
    KeepPolling,
    /// Transaction reached terminal confirmation.
    Confirmed,
    /// Transaction reached terminal failure (`rejected`/`failed`/`dropped`).
    TerminalFailure,
}

/// Decide how `wait_for_transaction` responds to an `octra_transaction` status.
#[cfg(any(feature = "cli", test, kani))]
pub const fn evaluate_tx_status(status: TxStatus) -> TxWaitAction {
    match status {
        TxStatus::Confirmed => TxWaitAction::Confirmed,
        TxStatus::Rejected | TxStatus::Failed | TxStatus::Dropped => TxWaitAction::TerminalFailure,
        TxStatus::Pending | TxStatus::Accepted | TxStatus::Unknown => TxWaitAction::KeepPolling,
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_submit_hash_and_receipt_disposition_fail_closed() {
        let hash_check = match kani::any::<u8>() % 3 {
            0 => SubmitHashCheck::Missing,
            1 => SubmitHashCheck::Mismatch,
            _ => SubmitHashCheck::Matched,
        };
        let hash_verdict = evaluate_submit_hash(hash_check);
        assert_eq!(
            hash_verdict == SubmitHashVerdict::Accepted,
            hash_check == SubmitHashCheck::Matched
        );

        let circle = match kani::any::<u8>() % 3 {
            0 => ReceiptCircleMatch::Missing,
            1 => ReceiptCircleMatch::Mismatch,
            _ => ReceiptCircleMatch::Matched,
        };
        let input = ReceiptDispositionInput {
            circle,
            success_true: kani::any(),
            has_receipt_error: kani::any(),
            has_sqlite_error_event: kani::any(),
        };
        let disposition = evaluate_receipt_disposition(input);
        if disposition == ReceiptDisposition::Confirmed {
            assert_eq!(input.circle, ReceiptCircleMatch::Matched);
            assert!(input.success_true);
            assert!(!input.has_receipt_error);
            assert!(!input.has_sqlite_error_event);
        }
        // Even if success == true, an octra.sqlite.error event NEVER confirms.
        if input.has_sqlite_error_event {
            assert_ne!(disposition, ReceiptDisposition::Confirmed);
        }
        // Missing or mismatched circle ALWAYS returns TargetMismatch.
        if input.circle != ReceiptCircleMatch::Matched {
            assert_eq!(disposition, ReceiptDisposition::TargetMismatch);
        }

        let status = match kani::any::<u8>() % 7 {
            0 => TxStatus::Pending,
            1 => TxStatus::Accepted,
            2 => TxStatus::Confirmed,
            3 => TxStatus::Rejected,
            4 => TxStatus::Failed,
            5 => TxStatus::Dropped,
            _ => TxStatus::Unknown,
        };
        let action = evaluate_tx_status(status);
        // Mempool `accepted` MUST NEVER be treated as confirmed.
        if status == TxStatus::Accepted {
            assert_eq!(action, TxWaitAction::KeepPolling);
        }
        assert_eq!(action == TxWaitAction::Confirmed, status == TxStatus::Confirmed);

        kani::cover!(hash_verdict == SubmitHashVerdict::RejectMissing);
        kani::cover!(hash_verdict == SubmitHashVerdict::RejectMismatch);
        kani::cover!(disposition == ReceiptDisposition::Confirmed);
        kani::cover!(disposition == ReceiptDisposition::TargetMismatch);
        kani::cover!(disposition == ReceiptDisposition::ExecutionFailed && input.success_true);
        kani::cover!(status == TxStatus::Accepted && action == TxWaitAction::KeepPolling);
        kani::cover!(action == TxWaitAction::TerminalFailure);
    }
}
