//! Octra Unit (`Ou`) budget types and rate/cap-aware Circle compute work math.
//!
//! Pure, zero-dependency production kernel shared directly with `formal/kani/`.

use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

/// Default exact OU budget for devnet SQL writes (`20_000_000` raw OU = devnet `20M` compute cap under `scalar_work`).
pub const DEFAULT_DEVNET_WRITE_OU: u64 = 20_000_000;
/// Default exact OU budget for mainnet SQL writes (`25_000` raw OU -> `25M` work units at 1000 work/raw).
pub const DEFAULT_MAINNET_WRITE_OU: u64 = 25_000;
/// Default compatibility OU budget for custom non-builtin chains when no scoped override is configured.
pub const DEFAULT_CUSTOM_WRITE_OU: u64 = 1_000;
/// Baseline fee floor for `deploy_circle` and `circle_program_update` without `scalar_work`.
pub const DEFAULT_CIRCLE_DEPLOY_MIN_OU: u64 = 200_000;
/// Pinned upper ceiling for RPC-reported base `deploy_circle` / `circle_program_update` minimum OU on mainnet
/// (`1.0 OCT`, independent of artifact-derived `scalar_work` code-load cost) so a hostile or stale RPC
/// cannot silently inflate shell or program deployment minimums.
pub const MAINNET_DEPLOY_MINIMUM_CAP_OU: u64 = 1_000_000;
/// Upstream `Scalar_work.load` multiplier per base64-encoded WASM character (`16`).
pub const SCALAR_CODE_LOAD_PER_BASE64_BYTE: u64 = 16;
/// Mainnet Circle compute work-per-raw conversion rate (`resource_lanes.ml::work_rate`).
pub const MAINNET_WORK_PER_RAW: u64 = 1_000;
/// Mainnet enhanced Circle compute work ceiling (`resource_lanes.ml::circle_update_max_ou`).
pub const MAINNET_CIRCLE_WORK_CAP: u64 = 154_000_000;
/// Standard Circle compute work ceiling when enhanced updates are inactive (devnet `Circle_compute` & views).
pub const STANDARD_CIRCLE_WORK_CAP: u64 = 20_000_000;
/// Declared (1:1) devnet work-per-raw conversion rate.
pub const DEVNET_WORK_PER_RAW: u64 = 1;
/// VM floor reserved for Circle calls (`resource_lanes.ml::vm_floor`).
pub const VM_FLOOR: u64 = 1_000_000;

/// Validated strictly-positive Octra Unit (`OU`) transaction budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ou(NonZeroU64);

impl Ou {
    /// Default devnet write budget (`20_000_000` OU).
    pub const DEFAULT_DEVNET: Self = Self(NonZeroU64::new(DEFAULT_DEVNET_WRITE_OU).unwrap());

    /// Default mainnet write budget (`25_000` OU).
    pub const DEFAULT_MAINNET: Self = Self(NonZeroU64::new(DEFAULT_MAINNET_WRITE_OU).unwrap());

    /// Compatibility default write budget for custom non-builtin chains (`1_000` OU).
    pub const DEFAULT_CUSTOM: Self = Self(NonZeroU64::new(DEFAULT_CUSTOM_WRITE_OU).unwrap());

    /// Construct an [`Ou`] from a raw `u64`, returning `None` for zero.
    pub const fn new(value: u64) -> Option<Self> {
        match NonZeroU64::new(value) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Construct an [`Ou`] from a [`NonZeroU64`].
    pub const fn from_non_zero(value: NonZeroU64) -> Self {
        Self(value)
    }

    /// Return the raw positive integer value.
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Parse a decimal integer string (stripping surrounding whitespace and leading zeros).
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let trimmed = text.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("OU must be a positive decimal integer");
        }
        let parsed = trimmed
            .parse::<u64>()
            .map_err(|_| "OU exceeds u64 range")?;
        Self::new(parsed).ok_or("OU must be greater than zero")
    }

    /// Return the canonical base-10 string with no leading zeros.
    pub fn as_decimal_string(self) -> String {
        self.0.get().to_string()
    }
}

impl From<NonZeroU64> for Ou {
    fn from(value: NonZeroU64) -> Self {
        Self(value)
    }
}

impl TryFrom<u64> for Ou {
    type Error = &'static str;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value).ok_or("OU must be greater than zero")
    }
}

impl FromStr for Ou {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for Ou {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Pure fee quote terms parsed from `octra_recommendedFee`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeeQuote {
    /// Minimum accepted raw OU, if reported by the node.
    pub minimum: Option<u64>,
    /// Base fee in raw OU, if reported by the node.
    pub base_fee: Option<u64>,
    /// Recommended raw OU, if reported by the node.
    pub recommended: Option<u64>,
    /// Work units granted per raw OU (`1000` on mainnet signed rate, `1` on declared devnet).
    pub work_per_raw: Option<u64>,
    /// Maximum Circle compute work cap (`154_000_000` on enhanced mainnet).
    pub work_cap: Option<u64>,
    /// Resource lane reported by the node (e.g., `"circle_compute"`, `"circle_metadata"`).
    pub lane: Option<String>,
}

/// Decision returned when an exact OU budget is accepted for Circle execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetDecision {
    /// Exact OU that will be signed into the transaction (never silently escalated).
    pub approved_ou: Ou,
    /// Compute work units granted by the network for `approved_ou`.
    pub granted_work: u64,
    /// Maximum useful OU that saturates `work_cap` at `work_per_raw`.
    pub max_useful_ou: u64,
}

/// Reason a requested exact OU budget was rejected pre-signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetReject {
    /// Node reported an invalid zero work rate or work cap.
    InvalidRate,
    /// Requested OU is below the node's required minimum; never auto-escalated.
    BelowMinimum {
        /// Caller-requested OU.
        requested: u64,
        /// Minimum OU required by the node.
        minimum: u64,
    },
    /// Requested OU exceeds the maximum useful OU for this network's work cap (e.g., devnet-sized 15M OU on mainnet).
    ExceedsWorkCap {
        /// Caller-requested OU.
        requested: u64,
        /// Maximum useful OU that saturates `work_cap`.
        max_useful_ou: u64,
        /// Work units per raw OU.
        work_per_raw: u64,
        /// Compute work cap.
        work_cap: u64,
    },
}

/// Compute exact Circle compute work granted for `ou` under `(work_per_raw, work_cap, vm_floor)`.
///
/// Mirrors `lite_node`'s `resource_lanes.ml::granted`:
/// `min(work_cap, max(vm_floor, work_per_raw * ou))` using overflow-safe arithmetic.
pub const fn granted_work(ou: Ou, work_per_raw: u64, work_cap: u64, vm_floor: u64) -> u64 {
    let raw_work = ou.get().saturating_mul(work_per_raw);
    let floored = if raw_work < vm_floor {
        vm_floor
    } else {
        raw_work
    };
    if floored > work_cap {
        work_cap
    } else {
        floored
    }
}

/// Compute standard padded base64 encoded length `4 * ceil(raw_bytes / 3)` using checked arithmetic.
pub const fn base64_encoded_len(raw_bytes: u64) -> Option<u64> {
    let Some(padded) = raw_bytes.checked_add(2) else {
        return None;
    };
    (padded / 3).checked_mul(4)
}

/// Compute upstream `Scalar_work.load(len(code_b64)) = 16 * base64_len(wasm_bytes)` using checked arithmetic.
///
/// Mirrors `lite_node`'s `consensus_circle_code_check.ml::wasm_work` and `scalar_work.ml::load`.
pub const fn scalar_code_load_work(wasm_bytes: u64) -> Option<u64> {
    let Some(b64_len) = base64_encoded_len(wasm_bytes) else {
        return None;
    };
    b64_len.checked_mul(SCALAR_CODE_LOAD_PER_BASE64_BYTE)
}

/// Compute minimum raw OU required for a WASM `deploy_circle` or `circle_program_update`.
///
/// When `scalar_work_active` is true, returns `max(network_minimum, 16 * len(code_b64))`.
/// Never overflows and never returns zero.
pub const fn required_code_deploy_ou(
    wasm_bytes: u64,
    network_minimum: u64,
    scalar_work_active: bool,
) -> Option<Ou> {
    let floor = if network_minimum == 0 {
        DEFAULT_CIRCLE_DEPLOY_MIN_OU
    } else {
        network_minimum
    };
    let required = if scalar_work_active {
        let Some(load) = scalar_code_load_work(wasm_bytes) else {
            return None;
        };
        if load > floor { load } else { floor }
    } else {
        floor
    };
    Ou::new(required)
}

/// Compute the smallest OU that reaches `work_cap` at `work_per_raw` (`ceil(work_cap / work_per_raw)`).
///
/// Returns `0` when `work_per_raw == 0` or `work_cap == 0`.
pub const fn max_useful_ou(work_per_raw: u64, work_cap: u64) -> u64 {
    if work_per_raw == 0 || work_cap == 0 {
        return 0;
    }
    let q = work_cap / work_per_raw;
    let r = work_cap % work_per_raw;
    if r == 0 { q } else { q.saturating_add(1) }
}

/// Validate a caller-supplied exact OU budget for a `circle_call` pre-signing.
///
/// Invariants:
/// - Never silently escalates `requested` above what the caller asked for (`approved_ou == requested`).
/// - Rejects `requested < minimum` with [`BudgetReject::BelowMinimum`].
/// - When `enforce_work_cap` is true (mainnet / rated networks with `work_per_raw > 1`),
///   rejects `requested > max_useful_ou(work_per_raw, work_cap)` with [`BudgetReject::ExceedsWorkCap`],
///   preventing devnet-scale `15_000_000` OU budgets from overpaying on mainnet.
pub const fn validate_circle_call_budget(
    requested: Ou,
    minimum: Option<u64>,
    work_per_raw: u64,
    work_cap: u64,
    enforce_work_cap: bool,
) -> Result<BudgetDecision, BudgetReject> {
    if work_per_raw == 0 || work_cap == 0 {
        return Err(BudgetReject::InvalidRate);
    }
    if let Some(min_ou) = minimum
        && requested.get() < min_ou
    {
        return Err(BudgetReject::BelowMinimum {
            requested: requested.get(),
            minimum: min_ou,
        });
    }
    let cap_ou = max_useful_ou(work_per_raw, work_cap);
    if enforce_work_cap && requested.get() > cap_ou {
        return Err(BudgetReject::ExceedsWorkCap {
            requested: requested.get(),
            max_useful_ou: cap_ou,
            work_per_raw,
            work_cap,
        });
    }
    let work = granted_work(requested, work_per_raw, work_cap, VM_FLOOR);
    Ok(BudgetDecision {
        approved_ou: requested,
        granted_work: work,
        max_useful_ou: cap_ou,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ou_parse_normalizes_and_rejects_zero_or_invalid() {
        assert_eq!(Ou::parse(" 0015000 ").unwrap().get(), 15_000);
        assert_eq!(Ou::parse("1").unwrap().as_decimal_string(), "1");
        for bad in ["", " ", "0", "000", "-1", "+1", "1.5", "abc", "18446744073709551616"] {
            assert!(Ou::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn mainnet_work_math_matches_upstream_and_blocks_devnet_15m_ou() {
        assert_eq!(
            max_useful_ou(MAINNET_WORK_PER_RAW, MAINNET_CIRCLE_WORK_CAP),
            154_000
        );
        let ok = validate_circle_call_budget(
            Ou::new(15_000).unwrap(),
            Some(1_000),
            MAINNET_WORK_PER_RAW,
            MAINNET_CIRCLE_WORK_CAP,
            true,
        )
        .unwrap();
        assert_eq!(ok.approved_ou.get(), 15_000);
        assert_eq!(ok.granted_work, 15_000_000);

        // Devnet-sized 15M OU MUST be rejected pre-signing on mainnet!
        let err = validate_circle_call_budget(
            Ou::new(15_000_000).unwrap(),
            Some(1_000),
            MAINNET_WORK_PER_RAW,
            MAINNET_CIRCLE_WORK_CAP,
            true,
        )
        .unwrap_err();
        assert_eq!(
            err,
            BudgetReject::ExceedsWorkCap {
                requested: 15_000_000,
                max_useful_ou: 154_000,
                work_per_raw: 1_000,
                work_cap: 154_000_000,
            }
        );

        // Below minimum never silently escalates.
        let low = validate_circle_call_budget(
            Ou::new(500).unwrap(),
            Some(1_000),
            MAINNET_WORK_PER_RAW,
            MAINNET_CIRCLE_WORK_CAP,
            true,
        )
        .unwrap_err();
        assert_eq!(
            low,
            BudgetReject::BelowMinimum {
                requested: 500,
                minimum: 1_000,
            }
        );

        // Artifact-derived scalar deploy OU matches upstream 16 * len(code_b64).
        assert_eq!(base64_encoded_len(542_326), Some(723_104));
        assert_eq!(scalar_code_load_work(542_326), Some(11_569_664));
        assert_eq!(
            required_code_deploy_ou(542_326, DEFAULT_CIRCLE_DEPLOY_MIN_OU, true)
                .unwrap()
                .get(),
            11_569_664
        );
        assert_eq!(
            required_code_deploy_ou(633_864, DEFAULT_CIRCLE_DEPLOY_MIN_OU, true)
                .unwrap()
                .get(),
            13_522_432
        );
        assert_eq!(
            required_code_deploy_ou(100, DEFAULT_CIRCLE_DEPLOY_MIN_OU, true)
                .unwrap()
                .get(),
            200_000
        );
        assert_eq!(
            required_code_deploy_ou(570_597, DEFAULT_CIRCLE_DEPLOY_MIN_OU, false)
                .unwrap()
                .get(),
            200_000
        );
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_scalar_code_deploy_ou_never_overflows_or_undercuts() {
        let wasm_bytes: u64 = kani::any();
        let network_minimum: u64 = kani::any();
        let scalar_active: bool = kani::any();
        // Bound to realistic max WASM envelope (<= 32 MiB) plus overflow edge probe.
        kani::assume(wasm_bytes <= 33_554_432 || wasm_bytes >= u64::MAX - 8);
        let res = required_code_deploy_ou(wasm_bytes, network_minimum, scalar_active);
        if wasm_bytes <= 33_554_432 {
            let ou = res.expect("valid WASM sizes must never overflow");
            let expected_floor = if network_minimum == 0 {
                DEFAULT_CIRCLE_DEPLOY_MIN_OU
            } else {
                network_minimum
            };
            assert!(ou.get() >= expected_floor);
            if scalar_active {
                let load = scalar_code_load_work(wasm_bytes).unwrap();
                assert!(ou.get() >= load);
                assert_eq!(load % 64, 0);
                kani::cover!(load > expected_floor);
            }
            kani::cover!(!scalar_active && ou.get() == expected_floor);
        } else if scalar_active {
            assert!(res.is_none());
            kani::cover!(res.is_none());
        }
    }

    #[kani::proof]
    fn prove_budget_never_escalates_and_caps_mainnet_work() {
        let raw: u64 = kani::any();
        kani::assume(raw > 0);
        let ou = Ou::new(raw).unwrap();
        let min_present: bool = kani::any();
        let min_val: u64 = kani::any();
        let minimum = if min_present { Some(min_val) } else { None };
        let enforce_cap: bool = kani::any();

        let result = validate_circle_call_budget(
            ou,
            minimum,
            MAINNET_WORK_PER_RAW,
            MAINNET_CIRCLE_WORK_CAP,
            enforce_cap,
        );

        match result {
            Ok(decision) => {
                // Exact non-escalation invariant: approved OU always equals requested OU.
                assert_eq!(decision.approved_ou, ou);
                if let Some(m) = minimum {
                    assert!(decision.approved_ou.get() >= m);
                }
                if enforce_cap {
                    assert!(decision.approved_ou.get() <= 154_000);
                }
                assert!(decision.granted_work <= MAINNET_CIRCLE_WORK_CAP);
                assert!(decision.granted_work >= VM_FLOOR);
                kani::cover!(enforce_cap && decision.approved_ou.get() == 15_000);
            }
            Err(BudgetReject::BelowMinimum { requested, minimum: m }) => {
                assert_eq!(requested, raw);
                assert!(raw < m);
                kani::cover!(raw < m);
            }
            Err(BudgetReject::ExceedsWorkCap {
                requested,
                max_useful_ou: cap,
                ..
            }) => {
                assert!(enforce_cap);
                assert_eq!(cap, 154_000);
                assert!(requested > 154_000);
                kani::cover!(requested == 15_000_000);
            }
            Err(BudgetReject::InvalidRate) => unreachable!(),
        }
    }

    #[kani::proof]
    fn prove_granted_work_bounded_for_arbitrary_rates() {
        let raw: u64 = kani::any();
        let rate: u64 = kani::any();
        let cap: u64 = kani::any();
        let floor: u64 = kani::any();
        kani::assume(raw > 0 && rate > 0 && cap > 0 && floor <= cap);
        let ou = Ou::new(raw).unwrap();
        let work = granted_work(ou, rate, cap, floor);
        assert!(work >= floor);
        assert!(work <= cap);
        let max_ou = max_useful_ou(rate, cap);
        assert!(max_ou >= 1);
        kani::cover!(work == floor);
        kani::cover!(work == cap);
    }
}
