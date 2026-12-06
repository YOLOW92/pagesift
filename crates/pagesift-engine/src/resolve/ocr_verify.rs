//! Bounded scanned-PDF / image `BudgetedOcr` reverification for 1.7 Resolve.
//!
//! Strictly enforces `pagesift_net::resources::active_budget()`, R4 GPU-prohibition guards
//! (`gpu_vram_cap_bytes == 0`, `PAGESIFT_GPU=off`, `CUDA_VISIBLE_DEVICES=""`), and
//! `pagesift_pdf::BudgetedOcr` deadline/device invariants whenever primary evidence is
//! insufficient or originates from scanned PDFs, annotating verification metadata with
//! `ocr_reverified`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pagesift_api::types::ScrapeOptions;
use pagesift_api::{ApiError, ErrorCode, PageBudget};
use pagesift_graph::SourceKind;
use pagesift_graph::resolve::{
    ConclusionRecord, ResolutionState, ResolveCheckRequest, ResolveGapKind,
};
use pagesift_net::resources::{ExecutionBudget, active_budget, memory_pressure};
use pagesift_pdf::{
    BudgetedOcr, Options as PdfOptions, PageOcr, PdfBudget, decode_image_file_with_budget,
    extract_with_budget,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::context::action_support::url_permitted;
use crate::context::ingest::{ContextDocumentInput, LoadedContextCorpus};
use crate::engine::{ACTION_ALLOWED_HOSTS, Scraper};

/// Metadata marker attached to reverified claims/evidence and check responses.
pub const OCR_REVERIFIED_TAG: &str = "ocr_reverified";
// [策略] 单次 Resolve 复核最多重扫 2 份扫描 PDF，控制尾延迟与内存峰值
const MAX_OCR_REVERIFY_DOCS: usize = 2;
// [策略] 单份扫描 PDF 复核硬上限 8 页，避免超大扫描册拖慢单次核验
const MAX_OCR_REVERIFY_PAGES: usize = 8;
// [策略] 单次 OCR 复核默认超时预算上限 15 秒（受 active_budget.deadline_ms 进一步夹紧）
const DEFAULT_OCR_REVERIFY_TIMEOUT_MS: u64 = 15_000;
// [策略] PDF 单元去除空白后少于 120 字符视作疑似未 OCR 的稀疏扫描文本
const SCANNED_SPARSE_TEXT_CHARS: usize = 120;
// [策略] 独立扫描图像复核像素硬上限 64M 像素，防止超大图像炸弹
const MAX_REVERIFY_IMAGE_PIXELS: u64 = 64_000_000;

/// Result of directly running bounded `BudgetedOcr` extraction over PDF or scanned-image bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrReverifyExtraction {
    #[serde(rename = "ocr_reverified")]
    pub ocr_reverified: bool,
    pub markdown: String,
    pub pages_processed: usize,
    pub ocr_pages: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub gpu_forbidden: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Outcome of the asynchronous pipeline scanned-PDF OCR reverification step.
#[derive(Debug, Clone, Default)]
pub struct OcrReverifyPipelineOutcome {
    pub ocr_reverified: bool,
    pub reverified_urls: Vec<String>,
    pub updated_docs: Vec<ContextDocumentInput>,
    pub requests_spent: usize,
    pub warnings: Vec<String>,
}

/// Check R4 GPU safety guard combining `ExecutionBudget` and process environment variables.
/// Returns `true` whenever GPU execution MUST be forbidden (always enforced on R4 hosts).
pub fn gpu_forbidden_for_ocr(budget: &ExecutionBudget) -> bool {
    if budget.gpu_vram_cap_bytes == 0 {
        return true;
    }
    if let Ok(val) = std::env::var("PAGESIFT_GPU") {
        let low = val.trim().to_ascii_lowercase();
        if matches!(low.as_str(), "off" | "0" | "false" | "cpu" | "none") {
            return true;
        }
    }
    if let Ok(val) = std::env::var("CUDA_VISIBLE_DEVICES") {
        let low = val.trim().to_ascii_lowercase();
        if low.is_empty() || matches!(low.as_str(), "-1" | "none" | "void") {
            return true;
        }
    }
    false
}

/// Derive a bounded [`PdfBudget`], absolute [`Instant`] deadline, and R4 `forbid_gpu` flag from
/// `pagesift_net::resources::active_budget()` + current memory pressure.
pub fn build_resolve_pdf_budget(
    caller_deadline_ms: Option<u64>,
) -> (PdfBudget, Option<Instant>, bool) {
    let budget = active_budget();
    let pressure = memory_pressure();
    let forbid_gpu = gpu_forbidden_for_ocr(&budget);

    let eff_ms = match (budget.deadline_ms, caller_deadline_ms) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => DEFAULT_OCR_REVERIFY_TIMEOUT_MS,
    };
    let deadline = if eff_ms == 0 {
        Some(Instant::now())
    } else {
        Instant::now().checked_add(Duration::from_millis(eff_ms))
    };

    let max_cpu_threads = if pagesift_flow::Pool::in_worker() {
        1
    } else {
        budget.effective_cpu_threads(pressure)
    };

    let pdf_budget = PdfBudget {
        max_cpu_threads,
        memory_cap_bytes: budget.memory_cap_bytes,
        gpu_vram_cap_bytes: if forbid_gpu {
            0
        } else {
            budget.gpu_vram_cap_bytes
        },
        deadline_ms: Some(eff_ms),
    };
    (pdf_budget, deadline, forbid_gpu)
}

/// Directly re-extract PDF bytes through [`BudgetedOcr`] + `extract_with_budget` under
/// `active_budget()` and R4 GPU-forbid guardrails.
pub fn reverify_pdf_bytes_with_budgeted_ocr(
    bytes: &[u8],
    ocr: Arc<dyn PageOcr>,
    max_pages: usize,
    caller_deadline_ms: Option<u64>,
) -> Result<OcrReverifyExtraction, ApiError> {
    let (pdf_budget, deadline, forbid_gpu) = build_resolve_pdf_budget(caller_deadline_ms);
    if pdf_budget.deadline_ms == Some(0) {
        return Err(ApiError::new(
            ErrorCode::Timeout,
            "OCR reverification blocked: execution budget deadline is 0 ms",
        ));
    }
    if pdf_budget.memory_cap_bytes == 0 || bytes.len() > pdf_budget.memory_cap_bytes {
        return Err(ApiError::invalid(
            "OCR reverification blocked: PDF exceeds active memory budget",
        ));
    }

    let budgeted_ocr = Arc::new(BudgetedOcr::new(ocr, deadline, forbid_gpu));
    // Explicit R4 pre-flight check: immediately reject CUDA devices when forbid_gpu == true!
    budgeted_ocr
        .prepare(deadline)
        .map_err(|msg| ApiError::unsupported(format!("budgeted OCR rejected: {msg}")))?;

    let opts = PdfOptions {
        timeout: pdf_budget.deadline_ms.map(Duration::from_millis),
        force_ocr: true,
        ocr: Some(budgeted_ocr.clone()),
        page_limit: Some(max_pages.clamp(1, MAX_OCR_REVERIFY_PAGES)),
        ..PdfOptions::default()
    };

    let doc = extract_with_budget(bytes, &opts, &pdf_budget).map_err(|e| match e {
        pagesift_pdf::Error::Timeout => ApiError::new(
            ErrorCode::Timeout,
            format!("PDF OCR reverification timed out: {e}"),
        ),
        other => ApiError::unsupported(format!("PDF OCR reverification failed: {other}")),
    })?;

    let mut warnings = doc.warnings.clone();
    if let Some(err) = &doc.ocr.error {
        warnings.push(format!("ocr_reverify_error:{err}"));
        if forbid_gpu && err.to_ascii_lowercase().contains("gpu ocr device") {
            return Err(ApiError::unsupported(format!(
                "budgeted OCR rejected GPU device: {err}"
            )));
        }
    }
    if let Some(fb) = &doc.ocr.fallback {
        warnings.push(format!("ocr_reverify_fallback:{fb}"));
    }

    let ocr_pages = doc.pages.iter().filter(|p| p.ocr).count();
    let device = doc
        .ocr
        .device
        .clone()
        .or_else(|| Some(budgeted_ocr.info().device));
    let has_text = !doc.markdown.trim().is_empty();
    let ocr_reverified = has_text && (ocr_pages > 0 || !doc.scanned);

    Ok(OcrReverifyExtraction {
        ocr_reverified,
        markdown: doc.markdown,
        pages_processed: doc.pages.len(),
        ocr_pages,
        device,
        gpu_forbidden: forbid_gpu,
        warnings,
    })
}

/// Directly re-extract a scanned page image (PNG/JPEG/BMP/TIFF/WebP) through [`BudgetedOcr`]
/// under `active_budget()` and R4 GPU-forbid guardrails.
pub fn reverify_scanned_image_with_budgeted_ocr(
    bytes: &[u8],
    ocr: Arc<dyn PageOcr>,
    caller_deadline_ms: Option<u64>,
) -> Result<OcrReverifyExtraction, ApiError> {
    let (pdf_budget, deadline, forbid_gpu) = build_resolve_pdf_budget(caller_deadline_ms);
    if pdf_budget.deadline_ms == Some(0) {
        return Err(ApiError::new(
            ErrorCode::Timeout,
            "OCR image reverification blocked: execution budget deadline is 0 ms",
        ));
    }
    let budgeted_ocr = BudgetedOcr::new(ocr, deadline, forbid_gpu);
    budgeted_ocr
        .prepare(deadline)
        .map_err(|msg| ApiError::unsupported(format!("budgeted OCR rejected: {msg}")))?;

    let gray = decode_image_file_with_budget(bytes, MAX_REVERIFY_IMAGE_PIXELS, &pdf_budget)
        .map_err(|msg| ApiError::unsupported(format!("image decode failed: {msg}")))?;
    let output = budgeted_ocr
        .recognize(gray.width, gray.height, &gray.pixels, deadline)
        .map_err(|msg| ApiError::unsupported(format!("budgeted OCR recognize failed: {msg}")))?;

    let mut warnings = Vec::new();
    if let Some(fb) = &output.fallback {
        warnings.push(format!("ocr_reverify_fallback:{fb}"));
    }
    if let Some(pe) = &output.partial_error {
        warnings.push(format!("ocr_reverify_partial:{pe}"));
    }
    let markdown = output
        .lines
        .iter()
        .map(|l| l.text.trim())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let ocr_reverified = !markdown.trim().is_empty();

    Ok(OcrReverifyExtraction {
        ocr_reverified,
        markdown,
        pages_processed: 1,
        ocr_pages: usize::from(ocr_reverified),
        device: output.device.or_else(|| Some(budgeted_ocr.info().device)),
        gpu_forbidden: forbid_gpu,
        warnings,
    })
}

/// Determine whether a [`ConclusionRecord`] has insufficient evidence or scanned-PDF gaps
/// that justify bounded OCR reverification.
pub fn needs_ocr_reverification(conclusion: &ConclusionRecord) -> bool {
    if matches!(
        conclusion.state,
        ResolutionState::Insufficient | ResolutionState::ScopeIncomplete
    ) {
        return true;
    }
    conclusion.claims.iter().any(|v| {
        v.claim.verifiable
            && (v.state == ResolutionState::Insufficient
                || v.gaps.iter().any(|g| {
                    matches!(
                        g.kind,
                        ResolveGapKind::MissingEvidence
                            | ResolveGapKind::UnitOrPeriodAmbiguous
                            | ResolveGapKind::InsufficientIndependentSources
                            | ResolveGapKind::InvalidOrInaccessibleCitation
                    )
                }))
    })
}

/// Collect permitted scanned/sparse PDF URLs from the loaded corpus, inline documents, and
/// explicit candidate URLs.
pub fn collect_scanned_pdf_candidates(
    req: &ResolveCheckRequest,
    corpus: &LoadedContextCorpus,
    inline_docs: &[ContextDocumentInput],
) -> Vec<String> {
    let mut urls = BTreeSet::new();

    for u in corpus.index.units.values() {
        let is_pdf =
            u.location.source_kind == SourceKind::Pdf || looks_like_pdf_url(&u.location.source_url);
        if is_pdf
            && text_looks_scanned_or_sparse(&u.text)
            && url_permitted(&u.location.source_url, &req.allowed_hosts)
        {
            urls.insert(u.location.source_url.clone());
        }
    }

    for doc in inline_docs {
        let is_pdf = doc.source_kind == Some(SourceKind::Pdf) || looks_like_pdf_url(&doc.url);
        if is_pdf
            && text_looks_scanned_or_sparse(&doc.markdown)
            && url_permitted(&doc.url, &req.allowed_hosts)
        {
            urls.insert(doc.url.clone());
        }
    }

    for cand in &req.candidate_urls {
        if looks_like_pdf_url(cand) && url_permitted(cand, &req.allowed_hosts) {
            urls.insert(cand.clone());
        }
    }

    urls.into_iter().take(MAX_OCR_REVERIFY_DOCS).collect()
}

/// Execute bounded scanned-PDF OCR reverification within `execute_check_with_budget` whenever
/// primary evidence is insufficient and scanned PDF candidates are available.
/// Enforces caller [`PageBudget`], redirect-safe `ACTION_ALLOWED_HOSTS`, tenant `owner`,
/// `active_budget()`, and R4 GPU-forbid invariants.
#[allow(clippy::too_many_arguments)]
pub async fn run_pipeline_ocr_reverification(
    scraper: &Scraper,
    tenant: Option<&str>,
    req: &ResolveCheckRequest,
    conclusion: &ConclusionRecord,
    corpus: &LoadedContextCorpus,
    inline_docs: &[ContextDocumentInput],
    remaining_budget: usize,
    page_budget: Option<Arc<dyn PageBudget>>,
) -> OcrReverifyPipelineOutcome {
    let mut out = OcrReverifyPipelineOutcome::default();
    if !needs_ocr_reverification(conclusion) || remaining_budget == 0 {
        return out;
    }

    let candidates = collect_scanned_pdf_candidates(req, corpus, inline_docs);
    if candidates.is_empty() {
        return out;
    }

    if !req.allow_network_acquisition {
        out.warnings
            .push("ocr_reverify_skipped:network_acquisition_disabled".to_owned());
        return out;
    }

    let (pdf_budget, _, forbid_gpu) = build_resolve_pdf_budget(None);
    if pdf_budget.deadline_ms == Some(0) || pdf_budget.memory_cap_bytes == 0 {
        out.warnings
            .push("ocr_reverify_skipped:active_budget_exhausted".to_owned());
        return out;
    }

    // Preserve prior observed_at_ms for existing historical PDFs so `as_of_ms` replay stays visible.
    let mut prior_observed: BTreeMap<String, u64> = BTreeMap::new();
    for u in corpus.index.units.values() {
        prior_observed
            .entry(u.location.source_url.clone())
            .and_modify(|ts| *ts = (*ts).min(u.observed_at_ms))
            .or_insert(u.observed_at_ms);
    }
    for d in inline_docs {
        if let Some(ts) = d.observed_at_ms {
            prior_observed.entry(d.url.clone()).or_insert(ts);
        }
    }

    let allowed_hosts_arc =
        (!req.allowed_hosts.is_empty()).then(|| Arc::new(req.allowed_hosts.clone()));
    let max_docs = remaining_budget.min(MAX_OCR_REVERIFY_DOCS);
    for url in candidates.into_iter().take(max_docs) {
        let page_lease = if let Some(ref budget) = page_budget {
            match budget.reserve().await {
                Ok(lease) => Some(lease),
                Err(err) => {
                    out.warnings.push(format!(
                        "ocr_reverify_budget_exhausted:{url}:{}:{}",
                        err.code.as_str(),
                        err.message
                    ));
                    break;
                }
            }
        } else {
            None
        };

        let opts = ScrapeOptions {
            parsers: Some(json!([{
                "type": "pdf",
                "mode": "ocr",
                "maxPages": MAX_OCR_REVERIFY_PAGES,
            }])),
            max_age: Some(0),
            timeout: pdf_budget.deadline_ms,
            owner: tenant.map(str::to_owned),
            ..ScrapeOptions::default()
        };
        out.requests_spent = out.requests_spent.saturating_add(1);
        let scrape_res = if let Some(ref hosts) = allowed_hosts_arc {
            ACTION_ALLOWED_HOSTS
                .scope(hosts.clone(), scraper.scrape(&url, &opts))
                .await
        } else {
            scraper.scrape(&url, &opts).await
        };
        match scrape_res {
            Ok(doc) => {
                if let Some(lease) = page_lease {
                    lease.commit().await;
                }
                let md = doc.markdown.as_deref().unwrap_or_default().trim();
                let used_ocr = doc
                    .metadata
                    .pagesift
                    .as_ref()
                    .and_then(|p| p.ocr.as_ref())
                    .is_some_and(|o| o.pages > 0);
                if !md.is_empty() && (used_ocr || !text_looks_scanned_or_sparse(md)) {
                    let mut input = ContextDocumentInput::from_api_document(&doc, &url);
                    input.source_kind = Some(SourceKind::Pdf);
                    if let Some(cutoff) = req.as_of_ms {
                        let hist_ts = prior_observed.get(&url).copied().unwrap_or(cutoff);
                        input.observed_at_ms = Some(hist_ts.min(cutoff));
                    }
                    out.updated_docs.push(input);
                    out.reverified_urls.push(url);
                    out.ocr_reverified = true;
                } else {
                    out.warnings
                        .push(format!("ocr_reverify_no_text_recovered:{url}"));
                }
            }
            Err(e) => {
                drop(page_lease);
                let msg = e.message.to_ascii_lowercase();
                if msg.contains("needs ocr turned on") {
                    out.warnings
                        .push("ocr_reverify_skipped:server_ocr_not_enabled".to_owned());
                    break;
                }
                if forbid_gpu && msg.contains("gpu ocr device") {
                    out.warnings
                        .push(format!("ocr_reverify_blocked_by_r4_gpu_guard:{url}"));
                } else {
                    out.warnings
                        .push(format!("ocr_reverify_failed:{url}:{}", e.message));
                }
            }
        }
    }

    out
}

/// Annotate `ocr_reverified` verification metadata strictly onto claims and evidence references
/// actually grounded in one of `reverified_urls` (never pollutes unrelated HTML-only claims).
pub fn annotate_ocr_reverified_metadata(
    conclusion: &mut ConclusionRecord,
    reverified_urls: &[String],
) {
    if reverified_urls.is_empty() {
        return;
    }
    let url_set: BTreeSet<&str> = reverified_urls.iter().map(String::as_str).collect();
    for verdict in &mut conclusion.claims {
        let mut claim_touched = false;
        for ev in verdict
            .supporting_evidence
            .iter_mut()
            .chain(verdict.refuting_evidence.iter_mut())
            .chain(verdict.qualifying_evidence.iter_mut())
        {
            if url_set.contains(ev.source_url.as_str()) {
                claim_touched = true;
                if !ev.match_reason.contains(OCR_REVERIFIED_TAG) {
                    ev.match_reason = format!("{}:{OCR_REVERIFIED_TAG}", ev.match_reason);
                }
            }
        }
        if claim_touched && !verdict.reasons.iter().any(|r| r == OCR_REVERIFIED_TAG) {
            verdict.reasons.push(OCR_REVERIFIED_TAG.to_owned());
        }
    }
}

/// Check whether a [`ConclusionRecord`] carries the `ocr_reverified` verification annotation.
pub fn is_conclusion_ocr_reverified(conclusion: &ConclusionRecord) -> bool {
    conclusion.claims.iter().any(|v| {
        v.reasons.iter().any(|r| r == OCR_REVERIFIED_TAG)
            || v.supporting_evidence
                .iter()
                .chain(v.refuting_evidence.iter())
                .chain(v.qualifying_evidence.iter())
                .any(|e| e.match_reason.contains(OCR_REVERIFIED_TAG))
    })
}

fn looks_like_pdf_url(url: &str) -> bool {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    base.to_ascii_lowercase().ends_with(".pdf")
}

fn text_looks_scanned_or_sparse(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.len() < SCANNED_SPARSE_TEXT_CHARS {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    low.contains("scanned_pages_without_ocr")
        || low.contains("ocr_incomplete")
        || low.contains("[scanned]")
        || low.contains("no text layer")
}
