//! Strict hard-ground-truth feedback gate and persistence for [`ContextLearnState`].
//!
//! Enforces the 1.6 Context learning contract: ONLY deterministic verification outcomes or
//! explicit objective ground-truth verdicts enter the calibration window (`is_hard_ground_truth = true`).
//! Weak signals (LLM self-grades, user silence, passive citation echoes, token-count reduction)
//! are deterministically rejected before touching calibration or drift detectors.

use pagesift_api::ApiError;
use pagesift_extract::context::ContextLearnState;
use serde::{Deserialize, Serialize};

use crate::context::action_support::{save_learn_state, try_load_learn_state};
use crate::engine::Scraper;

/// Provenance class of a learning feedback signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FeedbackSignalKind {
    /// Deterministic field-level format/unit/numeric/span check (`field_verify.rs`).
    DeterministicFieldVerify,
    /// Deterministic verified-active provenance & required-field check in `ActionMode::Verify`.
    DeterministicEvidenceGround,
    /// Explicit objective external verdict (oracle / test / human-audited ground truth).
    ExternalObjectiveOutcome,
    /// Weak signal: model self-reported score or confidence (STRICTLY REJECTED).
    LlmSelfGrade,
    /// Weak signal: absence of user follow-up / implicit silence (STRICTLY REJECTED).
    UserSilence,
    /// Weak signal: model merely cited or echoed a context chunk (STRICTLY REJECTED).
    ContextCitedByModel,
    /// Weak signal: prompt token count decreased without task-correctness check (STRICTLY REJECTED).
    TokenReductionOnly,
    /// Weak signal: unverified heuristic proxy (STRICTLY REJECTED).
    UnverifiedHeuristic,
}

impl FeedbackSignalKind {
    /// Returns `true` iff this signal qualifies as hard ground truth allowed into [`ContextLearnState`].
    #[inline]
    pub const fn is_hard_ground_truth(self) -> bool {
        matches!(
            self,
            Self::DeterministicFieldVerify
                | Self::DeterministicEvidenceGround
                | Self::ExternalObjectiveOutcome
        )
    }
}

/// One typed supervision observation submitted to the Context learning gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackSample {
    pub raw_score: f32,
    pub grounded_correct: bool,
    pub signal_kind: FeedbackSignalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Auditable outcome of applying a batch of [`FeedbackSample`]s through the hard-GT gate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackIngestSummary {
    pub accepted_hard_samples: usize,
    pub rejected_weak_samples: usize,
    #[serde(default)]
    pub skipped_disabled_or_frozen: usize,
    pub drift_triggered: bool,
    pub drift_fallbacks_total: u64,
    pub sample_count_after: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// Parse an optional `signalKind` string together with the legacy `isHardGroundTruth` boolean.
/// Explicit weak `signalKind` values ALWAYS stay weak even if `isHardGroundTruth` was sent as `true`.
pub fn parse_feedback_signal_kind(
    raw_signal: Option<&str>,
    explicit_hard_gt: Option<bool>,
) -> Result<FeedbackSignalKind, ApiError> {
    let Some(raw) = raw_signal.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(if explicit_hard_gt == Some(true) {
            FeedbackSignalKind::ExternalObjectiveOutcome
        } else {
            FeedbackSignalKind::UnverifiedHeuristic
        });
    };

    let normalized: String = raw
        .chars()
        .filter(|c| *c != '_' && *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();

    match normalized.as_str() {
        "deterministicfieldverify" | "fieldverify" => {
            Ok(FeedbackSignalKind::DeterministicFieldVerify)
        }
        "deterministicevidenceground" | "evidenceground" => {
            Ok(FeedbackSignalKind::DeterministicEvidenceGround)
        }
        "externalobjectiveoutcome" | "externalgroundtruth" | "hardgroundtruth" | "objective" => {
            Ok(FeedbackSignalKind::ExternalObjectiveOutcome)
        }
        "llmselfgrade" | "selfgrade" | "modelconfidence" | "llmselfeval" => {
            Ok(FeedbackSignalKind::LlmSelfGrade)
        }
        "usersilence" | "silence" | "nofollowup" => Ok(FeedbackSignalKind::UserSilence),
        "contextcitedbymodel" | "modelcited" | "citationecho" => {
            Ok(FeedbackSignalKind::ContextCitedByModel)
        }
        "tokenreductiononly" | "tokenreduction" | "compressiononly" => {
            Ok(FeedbackSignalKind::TokenReductionOnly)
        }
        "unverifiedheuristic" | "weak" | "heuristic" => Ok(FeedbackSignalKind::UnverifiedHeuristic),
        _ => Err(ApiError::invalid(format!(
            "invalid 'feedback.signalKind' '{raw}'"
        ))),
    }
}

/// Apply typed [`FeedbackSample`]s to `state`, strictly rejecting all weak signals and
/// triggering CUSUM/BOCPD distribution-drift fallback when hard-GT hit rate shifts downward.
pub fn record_feedback_samples(
    state: &mut ContextLearnState,
    samples: &[FeedbackSample],
) -> FeedbackIngestSummary {
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    let mut skipped_disabled_or_frozen = 0usize;
    let mut drift_triggered = false;

    for sample in samples {
        if !sample.signal_kind.is_hard_ground_truth() || !sample.raw_score.is_finite() {
            // Explicitly exercise the negative gate path and never mutate calibration state.
            let _ = state.observe_feedback(sample.raw_score, sample.grounded_correct, false);
            rejected += 1;
            continue;
        }
        if !state.enabled || state.frozen {
            skipped_disabled_or_frozen += 1;
            continue;
        }
        let drifted = state.observe_feedback(sample.raw_score, sample.grounded_correct, true);
        accepted += 1;
        drift_triggered |= drifted;
    }

    FeedbackIngestSummary {
        accepted_hard_samples: accepted,
        rejected_weak_samples: rejected,
        skipped_disabled_or_frozen,
        drift_triggered,
        drift_fallbacks_total: state.drift_fallbacks,
        sample_count_after: state.grounded_scores.len(),
        fallback_reason: state.last_fallback_reason.clone(),
    }
}

/// Atomically apply hard-ground-truth [`FeedbackSample`]s under the per-tenant `__learn__` lock
/// and persist the updated [`ContextLearnState`] when a persistent store is configured.
pub async fn persist_hard_feedback(
    scraper: &Scraper,
    tenant: Option<&str>,
    samples: &[FeedbackSample],
) -> Result<(FeedbackIngestSummary, ContextLearnState), ApiError> {
    let _learn_guard = scraper
        .context_source_lock(tenant, "__learn__")
        .lock_owned()
        .await;
    let mut state = try_load_learn_state(scraper, tenant)
        .await?
        .unwrap_or_default();
    let summary = record_feedback_samples(&mut state, samples);
    if summary.accepted_hard_samples > 0 && scraper.store_ref().is_some() {
        save_learn_state(scraper, tenant, &state).await?;
    }
    Ok((summary, state))
}
