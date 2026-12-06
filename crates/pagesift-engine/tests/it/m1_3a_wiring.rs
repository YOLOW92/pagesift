use std::sync::{Arc, Mutex};
use std::time::Instant;

use pagesift_api::types::{ScrapeOptions, Upload, UploadKind};
use pagesift_engine::{Scraper, ScraperConfig, office_markdown, text_weight};
use pagesift_net::resources::{ExecutionBudget, clear_execution_budget, set_execution_budget};
use pagesift_office::Format;
use pagesift_pdf::{OcrInfo, OcrLine, OcrOutput, PageOcr};

static BUDGET_LOCK: Mutex<()> = Mutex::new(());

struct BudgetGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl BudgetGuard {
    fn lock(budget: ExecutionBudget) -> Self {
        let g = BUDGET_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_execution_budget(budget);
        Self { _guard: g }
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        clear_execution_budget();
    }
}

#[derive(Debug)]
struct FakeOcr {
    device: &'static str,
    fallback: Option<String>,
}

impl PageOcr for FakeOcr {
    fn prepare(&self, _deadline: Option<Instant>) -> Result<(), String> {
        Ok(())
    }

    fn recognize(
        &self,
        _width: u32,
        _height: u32,
        _gray: &[u8],
        _deadline: Option<Instant>,
    ) -> Result<OcrOutput, String> {
        Ok(OcrOutput {
            lines: vec![OcrLine {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                text: "budgeted ok".to_owned(),
                score: 0.99,
                formula: false,
            }],
            device: Some(self.device.to_owned()),
            fallback: self.fallback.clone(),
            partial_error: None,
        })
    }

    fn info(&self) -> OcrInfo {
        OcrInfo {
            engine: "fake".to_owned(),
            model: "fake-v1".to_owned(),
            device: self.device.to_owned(),
            fallback: self.fallback.clone(),
            error: None,
        }
    }
}

fn minimal_png_1x1() -> Vec<u8> {
    // Valid 1x1 grayscale PNG (CRC verified)
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
        0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, // IHDR
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // 1x1
        0x08, 0x00, 0x00, 0x00, 0x00, 0x3A, 0x7E, 0x9B, 0x55, // 8-bit gray + CRC
        0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, // IDAT
        0x78, 0x9C, 0x63, 0x60, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, // zlib 00 00
        0xE2, 0x21, 0xBC, 0x33, // IDAT CRC
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82, // IEND
    ]
}

fn minimal_pdf() -> Vec<u8> {
    b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Count 1/Kids[3 0 R]>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]>>endobj\nxref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n0000000056 00000 n \n0000000112 00000 n \ntrailer<</Size 4/Root 1 0 R>>\nstartxref\n178\n%%EOF\n".to_vec()
}

#[test]
fn fast_text_weight_boundaries_mixed_utf8_narrow_cjk_and_concurrency() {
    assert_eq!(text_weight(""), 0);
    assert_eq!(text_weight(" \t\n\x0b\x0c\r"), 0);

    for len in 1..=65 {
        let mut s = String::with_capacity(len);
        for i in 0..len {
            s.push(match i % 7 {
                0 => ' ',
                1 => '\t',
                2 => '\x0b',
                3 => '\x0c',
                _ => 'x',
            });
        }
        let scalar: usize = s
            .chars()
            .filter(|c| !c.is_whitespace())
            .map(|_| 1usize)
            .sum();
        assert_eq!(text_weight(&s), scalar, "len={len}");
        for off in 1..=3.min(len) {
            if s.is_char_boundary(off) {
                let sub = &s[off..];
                let sub_scalar: usize = sub.chars().filter(|c| !c.is_whitespace()).count();
                assert_eq!(text_weight(sub), sub_scalar, "len={len} off={off}");
            }
        }
    }

    // Mixed ASCII + non-CJK UTF-8 + narrow CJK + U+20000 + chars outside narrow engine::is_cjk
    let mixed = "abc\x0b\x0cfooé\u{00A0}中文\u{20000}\u{1100}\u{FF01}";
    // abc(3) + fooé(4) + 中文(6) + \u{20000}(3) + \u{1100}(1) + \u{FF01}(1) = 18
    assert_eq!(text_weight(mixed), 18);

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                assert_eq!(text_weight(mixed), 18);
            });
        }
    });
}

#[tokio::test]
async fn hooks_installed_zstd_bounded_and_budget_enforcement() {
    let scraper = Scraper::new(ScraperConfig::default()).expect("scraper");

    // 1. Zstd archive decompression via registered bounded hook + memory_cap_bytes rejection
    let payload = b"name,value\nalpha,123\n".repeat(40);
    let compressed = pagesift_compress::compress(&payload, 3);
    {
        let _g = BudgetGuard::lock(ExecutionBudget::cpu_only(2, 1 << 20, None));
        let conv = office_markdown(&compressed, Format::Archive, None).expect("zstd ok");
        assert!(conv.markdown.contains("alpha,123"));
    }
    {
        let _g = BudgetGuard::lock(ExecutionBudget::cpu_only(2, 32, None));
        let err = office_markdown(&compressed, Format::Archive, None).unwrap_err();
        assert!(matches!(err, pagesift_office::Error::TooLarge(_)));
    }

    // 2. PDF parse with deadline_ms = Some(0) fails cleanly with Timeout
    {
        let _g = BudgetGuard::lock(ExecutionBudget::cpu_only(2, usize::MAX, Some(0)));
        let res = scraper
            .parse(
                Upload {
                    bytes: minimal_pdf(),
                    filename: "doc.pdf".into(),
                    content_type: Some("application/pdf".into()),
                    kind: UploadKind::Pdf,
                    url: None,
                },
                &ScrapeOptions::default(),
            )
            .await;
        assert!(res.is_err());
    }

    // 3. R4: gpu_vram_cap_bytes == 0 forbids CUDA OCR device via BudgetedOcr
    let cfg_cuda = ScraperConfig {
        ocr: Some(Arc::new(FakeOcr {
            device: "cuda:0",
            fallback: None,
        })),
        ..Default::default()
    };
    let scraper_cuda = Scraper::new(cfg_cuda).expect("scraper cuda");
    {
        let _g = BudgetGuard::lock(ExecutionBudget::cpu_only(2, 64 << 20, None));
        let res = scraper_cuda
            .parse(
                Upload {
                    bytes: minimal_png_1x1(),
                    filename: "img.png".into(),
                    content_type: Some("image/png".into()),
                    kind: UploadKind::Image("image/png"),
                    url: None,
                },
                &ScrapeOptions::default(),
            )
            .await;
        assert!(res.is_err());
    }

    // 4. CPU OCR with OOM fallback triggers note_gpu_stats + ocr_fallback warning
    let cfg_cpu = ScraperConfig {
        ocr: Some(Arc::new(FakeOcr {
            device: "cpu",
            fallback: Some("CUDA OOM fallback to cpu".to_owned()),
        })),
        ..Default::default()
    };
    let scraper_cpu = Scraper::new(cfg_cpu).expect("scraper cpu");
    {
        let _g = BudgetGuard::lock(ExecutionBudget::cpu_only(2, 64 << 20, None));
        let doc = scraper_cpu
            .parse(
                Upload {
                    bytes: minimal_png_1x1(),
                    filename: "img.png".into(),
                    content_type: Some("image/png".into()),
                    kind: UploadKind::Image("image/png"),
                    url: None,
                },
                &ScrapeOptions::default(),
            )
            .await
            .expect("cpu ocr parse");
        assert!(
            doc.markdown
                .as_deref()
                .unwrap_or_default()
                .contains("budgeted ok")
        );
        assert!(
            doc.metadata
                .pagesift
                .as_ref()
                .is_some_and(|m| m.warnings.iter().any(|w| w.contains("ocr_fallback")))
        );
    }

    let _ = scraper;
}
