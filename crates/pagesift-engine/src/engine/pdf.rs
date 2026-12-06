//! PDF → 文档：抓到的 PDF（`/v2/scrape`）和上传的 PDF（`/v2/parse`）走同一段代码，
//! `parsers` 的含义、错误码、时限都一样。选项照 Firecrawl 的 `parsers: [{type: "pdf", ...}]`。

use pagesift_api::types::{PageMarkdown, PdfParser};

use super::*;

/// [策略] 未知具体模型清单时单次 OCR GPU 显存保守预约 1 GiB（对齐 pagesift-ocr FROM_DIRS_GPU_VRAM_BASE）
pub(super) const DEFAULT_OCR_VRAM_ESTIMATE_BYTES: usize = 1usize << 30;

pub(super) fn remaining_ms(deadline: Instant) -> u64 {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        0
    } else {
        (rem.as_millis().min(u64::MAX as u128) as u64).max(1)
    }
}

pub(super) fn effective_deadline_ms(
    deadline: Option<Instant>,
    budget_deadline_ms: Option<u64>,
) -> Option<u64> {
    match (deadline.map(remaining_ms), budget_deadline_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn clamp_deadline(
    deadline: Option<Instant>,
    budget_deadline_ms: Option<u64>,
) -> Option<Instant> {
    let budget_deadline =
        budget_deadline_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    match (deadline, budget_deadline) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn is_oom_fallback(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("oom") || lower.contains("out of memory")
}

impl Scraper {
    /// 解析 PDF 字节，组装成和 scrape 相同的文档。`deadline` 是整个请求的截止时间（没有时解析时限全由 pagesift-pdf 按文件大小估计）。
    /// `parsers` 里没有 `pdf` 时不解析，和 Firecrawl 一样把原文件按 base64 放进 `markdown`/`html`。
    pub(super) async fn pdf_document(
        &self,
        bytes: Vec<u8>,
        opts: &ScrapeOptions,
        (mut meta, mut ext): (Metadata, PagesiftMeta),
        mut p: Progress,
        deadline: Option<Instant>,
    ) -> Result<Document, ApiError> {
        let parser = PdfParser::from_parsers(opts.parsers.as_ref())?;
        if parser.raw {
            let encoded = base64(&bytes);
            drop(bytes);
            let doc = Document {
                html: opts.wants("html").then(|| encoded.clone()),
                markdown: opts.wants("markdown").then_some(encoded),
                ..Default::default()
            };
            return Ok(finish(
                doc, meta, ext, p.timings, p.warnings, None, false, p.started,
            ));
        }
        // Firecrawl 的三种模式：fast 只读文字层；auto（默认）扫描页才 OCR；ocr 强制 OCR。
        // OCR 要服务端先打开（`[ocr] enabled`，打开才会下载模型），按请求只能选用不能开启
        let force_ocr = parser.mode.as_deref() == Some("ocr");
        if force_ocr && self.ocr.is_none() {
            return Err(ApiError::unsupported(
                "parsers[].mode \"ocr\" needs OCR turned on on this server: [ocr] enabled = true or --ocr",
            ));
        }
        let ocr = match parser.mode.as_deref() {
            Some("fast") => None,
            _ => self.ocr.clone(),
        };
        let engine = ocr.clone();
        let stage = self
            .policy
            .fetcher()
            .acquire_stage(pagesift_net::NetworkStage::Parse)
            .await;
        let budget = pagesift_net::resources::active_budget();
        let explicit_budget = pagesift_net::resources::has_explicit_budget();
        let pressure = pagesift_net::resources::memory_pressure();
        let (gpu_permit, compute_permit, effective_gpu_cap) = if ocr.is_some() {
            if budget.gpu_vram_cap_bytes == 0 {
                let compute = self
                    .render_stats
                    .compute_permit(budget.effective_cpu_threads(pressure), &budget)
                    .await;
                (None, Some(compute), 0usize)
            } else if let Some(gpu) = self
                .render_stats
                .gpu_permit(DEFAULT_OCR_VRAM_ESTIMATE_BYTES, &budget)
                .await
            {
                let compute = self.render_stats.compute_permit(1, &budget).await;
                (Some(gpu), Some(compute), budget.gpu_vram_cap_bytes)
            } else {
                let compute = self
                    .render_stats
                    .compute_permit(budget.effective_cpu_threads(pressure), &budget)
                    .await;
                (None, Some(compute), 0usize)
            }
        } else {
            (None, None, 0usize)
        };
        let forbid_gpu = effective_gpu_cap == 0 && explicit_budget;
        let pdf_gpu_cap = if forbid_gpu {
            0
        } else if effective_gpu_cap > 0 {
            effective_gpu_cap
        } else {
            usize::MAX
        };
        let t = Instant::now();
        let page_limit = parser.max_pages;
        // `exportImages`：识别全部图片、Markdown 按阅读顺序引用 `images/<id>`、按原编码导出
        let export = opts.export_images;
        // 字节移进解析任务，解析完就释放；时限从拿到 CPU 名额时算剩下多少
        // 解析时限由 pagesift-pdf 按"字节数 → 耗时"的回归给出（0.88），请求的截止时间只作硬上限
        let result = cpu_task(move || {
            let _gpu_permit = gpu_permit;
            let _compute_permit = compute_permit;
            let pdf_budget = pagesift_pdf::PdfBudget {
                max_cpu_threads: if pagesift_flow::Pool::in_worker() {
                    1
                } else {
                    budget.effective_cpu_threads(pressure)
                },
                memory_cap_bytes: budget.memory_cap_bytes,
                gpu_vram_cap_bytes: pdf_gpu_cap,
                deadline_ms: effective_deadline_ms(deadline, budget.deadline_ms),
            };
            let popts = pagesift_pdf::Options {
                timeout: deadline.map(|d| d.saturating_duration_since(Instant::now())),
                force_ocr,
                ocr,
                page_limit,
                images: pagesift_pdf::ImageOptions {
                    list: export,
                    markdown: export,
                    export,
                },
                ..Default::default()
            };
            pagesift_pdf::extract_with_budget(&bytes, &popts, &pdf_budget)
        })
        .await?;
        let pdf = match result {
            Ok(pdf) => {
                stage.finish(pagesift_net::StageOutcome::Success);
                pdf
            }
            Err(error) => {
                stage.finish(pagesift_net::StageOutcome::DeterministicFailure);
                return Err(pdf_error(error));
            }
        };
        p.timings.insert("pdf".into(), ms(t.elapsed()));
        if pdf.scanned && parser.mode.as_deref() == Some("fast") {
            // Firecrawl 在 fast 模式遇到扫描件也是报错（SCRAPE_PDF_OCR_REQUIRED），不返回空正文
            return Err(ApiError::unsupported(
                "this PDF is scanned and needs OCR; parsers mode \"fast\" reads the text layer only",
            ));
        }
        let scanned_pages = pdf.pages.iter().filter(|p| p.scanned).count();
        let ocr_pages = pdf.pages.iter().filter(|p| p.ocr).count();
        match engine {
            Some(engine) => {
                // 只报这份文档的情况：引擎是共用的，别的文档的退回和失败不算到这里
                let info = engine.info();
                if let Some(error) = &pdf.ocr.error {
                    p.warnings.push(format!("ocr_failed: {error}"));
                }
                if let Some(reason) = &pdf.ocr.fallback {
                    if is_oom_fallback(reason) {
                        self.render_stats.note_gpu_stats(1);
                    }
                    p.warnings.push(format!("gpu_fallback: {reason}"));
                }
                let no_text = pdf.pages.iter().filter(|p| p.scanned && !p.ocr).count();
                if no_text > 0 {
                    p.warnings.push(format!(
                        "ocr_incomplete: {no_text} of {scanned_pages} scanned pages have no OCR text"
                    ));
                }
                if ocr_pages > 0 {
                    ext.ocr = Some(pagesift_api::types::OcrMeta {
                        engine: info.engine,
                        model: info.model,
                        device: pdf.ocr.device.clone().unwrap_or(info.device),
                        pages: ocr_pages,
                        fallback: pdf.ocr.fallback.is_some(),
                    });
                }
            }
            None if scanned_pages > 0 => p.warnings.push(format!(
                "{}: {scanned_pages} of {} pages are scanned images with no text layer; turn on OCR with [ocr] enabled = true or --ocr",
                // 整份是扫描件才算结果有风险；文字 PDF 里夹一页整页图（如封面）只提示
                if pdf.scanned { "scanned_pages_without_ocr" } else { "some_pages_scanned" },
                pdf.pages.len()
            )),
            None => {}
        }
        let total = pdf.metadata.page_count;
        let converted = pdf.pages.len();
        if converted < total {
            p.warnings.push(format!(
                "max_pages: converted the first {converted} of {total} pages"
            ));
        }
        // 损坏的文件部分恢复：pdf_repaired、pages_missing
        p.warnings.extend(pdf.warnings);
        let empty_non_scanned = pdf
            .pages
            .iter()
            .filter(|pg| !pg.scanned && pg.markdown.trim().is_empty())
            .count();
        if let Some(warning) = empty_pdf_pages_warning(
            converted,
            empty_non_scanned,
            !pdf.markdown.trim().is_empty(),
        ) {
            p.warnings.push(warning);
        }
        meta.title = pdf.metadata.title.clone();
        // /Info 没有标题时用版面推断的标题（第一页的一级标题），并标明来源
        if meta.title.is_none()
            && let Some(title) = pdf.inferred_title
        {
            meta.title = Some(title);
            meta.extra.insert("titleSource".into(), "inferred".into());
        }
        // 和 Firecrawl 一样：numPages 是实际转换的页数，totalPages 是整个文件的页数
        meta.extra.insert("numPages".into(), converted.into());
        meta.extra.insert("totalPages".into(), total.into());
        let mut attachments = Vec::new();
        let mut image_names = Vec::new();
        let mut image_assets = Vec::new();
        for img in pdf.images {
            let original_name = img.file_name();
            match img.data {
                Some(data) => {
                    if let Some(format) = pagesift_api::types::attachment::sniff_image_format(&data)
                    {
                        // PDF's image hash describes the source stream. PNG,
                        // TIFF and JBIG2 exports can contain different bytes,
                        // so the attachment must hash the exported bytes.
                        let attachment = pagesift_api::types::Attachment::new(data, format, None);
                        if original_name != attachment.id {
                            image_names.push((original_name, attachment.id.clone()));
                        }
                        if !attachments
                            .iter()
                            .any(|a: &pagesift_api::types::Attachment| a.hash == attachment.hash)
                        {
                            attachments.push(attachment);
                        }
                    } else {
                        p.warnings.push(format!(
                            "image_not_exported: {original_name}: unrecognized image bytes"
                        ));
                        if opts.image_assets.is_some() {
                            image_assets.push(pagesift_api::types::ImageAssetResult {
                                source: format!("images/{original_name}"),
                                status: pagesift_api::types::ImageAssetStatus::Failed,
                                id: None,
                                mime: None,
                                bytes: None,
                                reason: Some("unrecognized_image_bytes".into()),
                            });
                        }
                    }
                }
                None if export => {
                    let reason = img
                        .export_error
                        .as_deref()
                        .unwrap_or("unsupported encoding");
                    p.warnings.push(format!(
                        "image_not_exported: {}: {reason}",
                        img.hash.get(..32).unwrap_or(&img.hash)
                    ));
                    if opts.image_assets.is_some() {
                        image_assets.push(pagesift_api::types::ImageAssetResult {
                            source: format!("images/{original_name}"),
                            status: pagesift_api::types::ImageAssetStatus::Failed,
                            id: None,
                            mime: None,
                            bytes: None,
                            reason: Some(reason.to_string()),
                        });
                    }
                }
                None => {}
            }
        }
        let pages = parser.pages.then(|| {
            pdf.pages
                .into_iter()
                .map(|page| PageMarkdown {
                    page_number: page.number,
                    markdown: rewrite_exported_image_names(page.markdown, &image_names),
                })
                .collect()
        });
        let graph_opts = crate::graph::effective_graph_options(opts);
        let full_markdown = rewrite_exported_image_names(pdf.markdown, &image_names);
        let content_hash = pagesift_graph::sha256_hex(full_markdown.as_bytes());
        if ext.content_hash.is_none() {
            ext.content_hash = Some(content_hash.clone());
        }
        let pdf_attachments: Vec<(String, Option<String>, Option<String>)> = attachments
            .iter()
            .map(|a| {
                let path = a
                    .source
                    .clone()
                    .unwrap_or_else(|| format!("images/{}", a.id));
                (
                    path.clone(),
                    Some(format!("image/{}", a.format)),
                    Some(path),
                )
            })
            .collect();
        let is_upload = ext.engine.as_deref() == Some("upload");
        let mut out = finish(
            Document {
                markdown: (opts.wants("markdown") || graph_opts.is_some()).then_some(full_markdown),
                pages,
                attachments,
                image_assets,
                ..Default::default()
            },
            meta,
            ext,
            p.timings,
            p.warnings,
            None,
            false,
            p.started,
        );
        if let Some(gopts) = &graph_opts {
            let ps = out.metadata.pagesift.as_ref();
            let engine = ps
                .and_then(|m| m.engine.clone())
                .unwrap_or_else(|| "pdf".to_string());
            let etag = ps.and_then(|m| m.etag.clone());
            let last_modified = ps.and_then(|m| m.last_modified.clone());
            let store = self.store.as_ref().filter(|_| !is_upload);
            crate::graph::build_and_attach_page_graph(
                store,
                gopts,
                &mut out,
                crate::graph::PageGraphSeed {
                    source_kind: pagesift_graph::SourceKind::Pdf,
                    engine,
                    content_hash: Some(content_hash),
                    etag,
                    last_modified,
                    attachments: pdf_attachments,
                    tenant: opts.effective_graph_tenant(),
                    ..Default::default()
                },
            );
            if !opts.wants("markdown") {
                out.markdown = None;
            }
        }
        Ok(out)
    }
}

/// Rename only generated PDF image destinations, keeping unrelated Markdown
/// unchanged. The source PDF image id may hash compressed input rather than
/// the actual bytes of the exported image.
fn rewrite_exported_image_names(markdown: String, names: &[(String, String)]) -> String {
    const PREFIX: &str = "](images/";
    if names.is_empty() || !markdown.contains(PREFIX) {
        return markdown;
    }
    // [策略] 少量重命名项（<= 8）直接切片线性查找省掉哈希表分配，更多项切到 HashMap
    const LINEAR_LOOKUP_MAX: usize = 8;
    // [策略] 新哈希文件名可能略长于旧名，预留 32 字节缓冲余量避免追加时二次扩容
    const EXTRA_RESERVE: usize = 32;
    let lookup_map: Option<std::collections::HashMap<&str, &str>> =
        (names.len() > LINEAR_LOOKUP_MAX).then(|| {
            names
                .iter()
                .map(|(old, new)| (old.as_str(), new.as_str()))
                .collect()
        });
    let lookup = |old: &str| -> Option<&str> {
        if let Some(map) = &lookup_map {
            map.get(old).copied()
        } else {
            names
                .iter()
                .find_map(|(k, v)| (k == old).then_some(v.as_str()))
        }
    };
    let mut out: Option<String> = None;
    let mut last_copied = 0usize;
    let mut cursor = 0usize;
    while let Some(rel) = markdown[cursor..].find(PREFIX) {
        let name_start = cursor + rel + PREFIX.len();
        let Some(end_rel) = markdown[name_start..]
            .bytes()
            .position(|b| matches!(b, b')' | b'\r' | b'\n' | b' ' | b'\t'))
        else {
            break;
        };
        let name_end = name_start + end_rel;
        if markdown.as_bytes().get(name_end) == Some(&b')')
            && let Some(new_name) = lookup(&markdown[name_start..name_end])
        {
            let buf =
                out.get_or_insert_with(|| String::with_capacity(markdown.len() + EXTRA_RESERVE));
            buf.push_str(&markdown[last_copied..name_start]);
            buf.push_str(new_name);
            last_copied = name_end;
            cursor = name_end + 1;
            continue;
        }
        cursor = name_start;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&markdown[last_copied..]);
            buf
        }
        None => markdown,
    }
}

/// PDF 读不了是文件本身的问题（4xx），不是上游故障：坏文件 400 INVALID_REQUEST，
/// 加密 400 UNSUPPORTED_OPTION，超限 413，解析超时 408。
pub(super) fn pdf_error(e: pagesift_pdf::Error) -> ApiError {
    use pagesift_pdf::Error as E;
    let code = match e {
        E::Encrypted => ErrorCode::UnsupportedOption,
        E::TooLarge(_) => ErrorCode::TooLarge,
        E::Timeout => ErrorCode::Timeout,
        _ => ErrorCode::InvalidRequest,
    };
    ApiError::new(code, format!("could not read PDF: {e}"))
}

/// 标准 base64（RFC 4648，带补位）：复用 `pagesift-base64`（`yolow64` SIMD 加速）。
fn base64(bytes: &[u8]) -> String {
    pagesift_base64::STANDARD
        .encode_to_string(bytes)
        .expect("PDF byte slice fits within base64 usize capacity")
}

fn empty_pdf_pages_warning(
    converted: usize,
    empty_non_scanned: usize,
    has_markdown: bool,
) -> Option<String> {
    if empty_non_scanned == 0 || !has_markdown {
        return None;
    }
    if empty_non_scanned >= 2 || empty_non_scanned * 2 >= converted {
        Some(format!(
            "empty_pdf_pages: {empty_non_scanned} of {converted} non-scanned pages yielded empty text"
        ))
    } else {
        Some(format!(
            "blank_pdf_pages: {empty_non_scanned} of {converted} non-scanned pages had no extractable text"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_image_renaming_keeps_unrelated_text() {
        let md = "![x](images/source.png) text images/source.png ![y](images/other.png)";
        let names = [("source.png".to_string(), "content.png".to_string())];
        assert_eq!(
            rewrite_exported_image_names(md.into(), &names),
            "![x](images/content.png) text images/source.png ![y](images/other.png)"
        );
        // 大量重命名映射走 HashMap 单遍替换，且不会出现链式二次替换（a->b, b->c 只把原 a 换成 b）
        let pairs: Vec<(String, String)> = (0..12)
            .map(|i| (format!("img{i}.png"), format!("img{}.png", i + 1)))
            .collect();
        let multi = "![0](images/img0.png) ![5](images/img5.png) ![keep](images/unlisted.png)";
        assert_eq!(
            rewrite_exported_image_names(multi.into(), &pairs),
            "![0](images/img1.png) ![5](images/img6.png) ![keep](images/unlisted.png)"
        );
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), want);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0x00]), "//4A");
    }

    #[test]
    fn pdf_errors_are_caller_errors() {
        use pagesift_pdf::Error as E;
        for (e, code) in [
            (E::Encrypted, ErrorCode::UnsupportedOption),
            (E::TooLarge("page count"), ErrorCode::TooLarge),
            (E::Timeout, ErrorCode::Timeout),
            (E::Malformed("x".into()), ErrorCode::InvalidRequest),
        ] {
            assert_eq!(pdf_error(e).code, code);
        }
    }

    #[test]
    fn empty_pdf_pages_warns_when_significant_non_scanned_pages_are_empty() {
        assert_eq!(empty_pdf_pages_warning(2, 0, true), None);
        assert_eq!(empty_pdf_pages_warning(2, 2, false), None);

        let risk = empty_pdf_pages_warning(2, 1, true).unwrap();
        assert!(risk.starts_with("empty_pdf_pages:"), "{risk}");
        assert!(crate::notice::is_content_risk(&risk));

        let multi = empty_pdf_pages_warning(10, 2, true).unwrap();
        assert!(multi.starts_with("empty_pdf_pages:"), "{multi}");
        assert!(crate::notice::is_content_risk(&multi));

        let minor = empty_pdf_pages_warning(10, 1, true).unwrap();
        assert!(minor.starts_with("blank_pdf_pages:"), "{minor}");
        assert!(!crate::notice::is_content_risk(&minor));
    }
}
