use std::sync::Arc;
use std::thread;

use crate::{
    CompressOptions, Error, compress, compress_into_budget, compress_with_budget, decompress,
    decompress_into_budget, decompress_with_budget, fast_header, shrink_tls_buffers,
};

#[test]
fn prealloc_hint_handles_empty_short_skippable_and_malformed_headers() {
    assert_eq!(fast_header::prealloc_hint(b"", 1024), 0);
    assert_eq!(fast_header::prealloc_hint(b"\x28\xB5\x2F\xFD\x20", 1024), 0);
    // Skippable frame magic 0x184D2A50..=0x184D2A5F (little-endian: 50 2A 4D 18)
    assert_eq!(
        fast_header::prealloc_hint(&[0x50, 0x2A, 0x4D, 0x18, 0, 0, 0, 0], 1024),
        0
    );
    // Unused bit (0x10) and reserved bit (0x08) must return 0
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x30, 10], 1024),
        0
    );
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x28, 10], 1024),
        0
    );
    // Dictionary ID present (did_flag = 1) must return 0
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x21, 10, 1], 1024),
        0
    );
    // Unknown FCS (fcs_flag == 0 && !single) must return 0
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x00, 0x00], 1024),
        0
    );
    // Truncated 4-byte FCS header
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0xA0, 1, 2], 1024),
        0
    );
}

#[test]
fn prealloc_hint_parses_all_fcs_widths_and_enforces_caps() {
    // 1-byte FCS (single segment, fcs_flag = 0 -> fd = 0x20)
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x20, 42], 1024),
        42
    );
    // 2-byte FCS (single segment, fcs_flag = 1 -> fd = 0x60, value 10 + 256 = 266)
    assert_eq!(
        fast_header::prealloc_hint(&[0x28, 0xB5, 0x2F, 0xFD, 0x60, 10, 0], 1024),
        266
    );
    // 4-byte FCS with window descriptor (!single, fcs_flag = 2 -> fd = 0x80)
    let mut hdr4 = vec![0x28, 0xB5, 0x2F, 0xFD, 0x80, 0x00];
    hdr4.extend_from_slice(&1000u32.to_le_bytes());
    assert_eq!(fast_header::prealloc_hint(&hdr4, 1 << 20), 1000);
    // Bomb cap: 10-byte input -> 256x = 2560 max hint even if FCS claims 100_000
    let mut bomb4 = vec![0x28, 0xB5, 0x2F, 0xFD, 0x80, 0x00];
    bomb4.extend_from_slice(&100_000u32.to_le_bytes());
    assert_eq!(
        fast_header::prealloc_hint(&bomb4, 1 << 20),
        bomb4.len() * 256
    );
    // When fcs > max_out, return 0 so yolowzstd rejects without preallocating
    assert_eq!(fast_header::prealloc_hint(&bomb4, 50_000), 0);

    // 8-byte FCS (single segment, fcs_flag = 3 -> fd = 0xE0)
    let mut hdr8 = vec![0x28, 0xB5, 0x2F, 0xFD, 0xE0];
    hdr8.extend_from_slice(&2048u64.to_le_bytes());
    assert_eq!(fast_header::prealloc_hint(&hdr8, 4096), 2048);
}

#[test]
fn roundtrip_and_budget_constraints_work() {
    let payload: Vec<u8> = (0..150_000usize).map(|i| (i % 251) as u8).collect();
    let opts = CompressOptions::new(3).with_threads(4);
    let compressed = compress_with_budget(&payload, &opts, 1, 64 << 10, false);
    let decompressed = decompress_with_budget(&compressed, usize::MAX, 1, 1 << 20, false).unwrap();
    assert_eq!(decompressed, payload);

    // Exceeding memory_cap_bytes fails cleanly with TooLarge
    let err = decompress_with_budget(&compressed, usize::MAX, 2, 1024, true).unwrap_err();
    assert!(matches!(err, Error::TooLarge));

    // Into-budget and shrink_tls_buffers
    let mut out = Vec::new();
    compress_into_budget(
        &payload,
        &mut out,
        &CompressOptions::new(0).with_threads(8),
        1,
        1 << 20,
        true,
    );
    let mut back = Vec::new();
    decompress_into_budget(&out, &mut back, usize::MAX, 1, 1 << 20, true).unwrap();
    assert_eq!(back, payload);

    // Empty roundtrip
    let c_empty = compress(b"", 3);
    assert_eq!(decompress(&c_empty, 16).unwrap(), b"");

    shrink_tls_buffers();
}

#[test]
fn concurrent_budget_compress_decompress_stress() {
    let base: Arc<Vec<u8>> = Arc::new((0..32_768usize).map(|i| ((i * 31) % 255) as u8).collect());
    let mut handles = Vec::new();
    for tid in 0..8usize {
        let data = Arc::clone(&base);
        handles.push(thread::spawn(move || {
            for iter in 0..24usize {
                let slice = &data[..((iter * 997 + tid * 131) % data.len())];
                let pressure = (iter + tid) % 3 == 0;
                let opts = CompressOptions::new(if iter % 4 == 0 { 0 } else { 3 }).with_threads(4);
                let z = compress_with_budget(slice, &opts, 1, 512 << 10, pressure);
                let out = decompress_with_budget(&z, 1 << 20, 1, 512 << 10, pressure).unwrap();
                assert_eq!(out, slice);
                if iter % 7 == 0 {
                    shrink_tls_buffers();
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}
