use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{
    BudgetedOcr, Error, OcrInfo, OcrOutput, Options, PageOcr, PdfBudget,
    decode_image_file_with_budget, extract_with_budget, extract_with_deadline,
};

#[derive(Debug)]
struct FakeOcr {
    device: &'static str,
}

impl PageOcr for FakeOcr {
    fn recognize(
        &self,
        _width: u32,
        _height: u32,
        _gray: &[u8],
        _deadline: Option<Instant>,
    ) -> Result<OcrOutput, String> {
        Ok(OcrOutput {
            device: Some(self.device.to_owned()),
            ..Default::default()
        })
    }

    fn info(&self) -> OcrInfo {
        OcrInfo {
            device: self.device.to_owned(),
            ..Default::default()
        }
    }
}

#[test]
fn pdf_budget_clamp_options_preserves_adaptive_timeout_and_bounds_streams() {
    let budget = PdfBudget::cpu_only(2, 8 << 20, Some(1500));
    let opts_text = Options {
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let clamped_text = budget.clamp_options(&opts_text);
    assert!(clamped_text.adaptive_timeout);
    assert_eq!(clamped_text.timeout, Some(Duration::from_millis(1500)));
    assert_eq!(clamped_text.max_input_bytes, 8 << 20);
    assert_eq!(clamped_text.max_stream_bytes, (8 << 20) / 4);

    let opts_ocr = Options {
        timeout: Some(Duration::from_millis(200)),
        ocr: Some(Arc::new(FakeOcr { device: "cpu" })),
        ..Default::default()
    };
    let clamped_ocr = budget.clamp_options(&opts_ocr);
    assert!(clamped_ocr.adaptive_timeout);
    assert_eq!(clamped_ocr.timeout, Some(Duration::from_millis(200)));
    assert_eq!(clamped_ocr.max_stream_bytes, (8 << 20) / 8);
}

#[test]
fn budgeted_ocr_blocks_cuda_when_vram_cap_is_zero() {
    let gpu_ocr = BudgetedOcr::new(Arc::new(FakeOcr { device: "cuda:0" }), None, true);
    assert!(gpu_ocr.prepare(None).is_err());
    assert!(gpu_ocr.recognize(4, 4, &[0; 16], None).is_err());

    let cpu_ocr = BudgetedOcr::new(Arc::new(FakeOcr { device: "cpu" }), None, true);
    assert!(cpu_ocr.prepare(None).is_ok());
    assert_eq!(
        cpu_ocr
            .recognize(4, 4, &[0; 16], None)
            .unwrap()
            .device
            .as_deref(),
        Some("cpu")
    );
}

#[test]
fn extract_and_decode_respect_zero_budgets_and_malformed_inputs() {
    let zero_time = PdfBudget::cpu_only(1, 1 << 20, Some(0));
    assert_eq!(
        extract_with_budget(b"%PDF-1.4", &Options::default(), &zero_time).unwrap_err(),
        Error::Timeout
    );

    let zero_mem = PdfBudget::cpu_only(1, 0, None);
    assert_eq!(
        extract_with_budget(b"%PDF-1.4", &Options::default(), &zero_mem).unwrap_err(),
        Error::TooLarge("memory budget")
    );

    // wall-clock: constructs an already-expired deadline (<= now) to trigger rem.is_zero(); monotonic clock guarantees this on any machine speed
    let past = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(10))
            .unwrap_or_else(Instant::now),
    );
    assert_eq!(
        extract_with_deadline(b"%PDF-1.4", &Options::default(), past).unwrap_err(),
        Error::Timeout
    );

    assert!(matches!(
        extract_with_budget(b"not a pdf", &Options::default(), &PdfBudget::default()),
        Err(Error::Malformed(_))
    ));

    assert!(decode_image_file_with_budget(b"bad", 100, &zero_time).is_err());
    assert!(decode_image_file_with_budget(b"bad", 100, &zero_mem).is_err());
    assert!(decode_image_file_with_budget(b"not-an-image", 100, &PdfBudget::default()).is_err());
}
