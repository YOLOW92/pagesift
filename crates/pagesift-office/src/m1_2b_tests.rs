use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::{
    Converted, Error, Format, Limits, Options, convert_with_budget, convert_with_budget_and_zstd,
};

fn make_ustar_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for (name, data) in files {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len()].copy_from_slice(nb);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let sum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        let sum_oct = format!("{sum:06o}\0 ");
        hdr[148..156].copy_from_slice(sum_oct.as_bytes());
        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar.resize(tar.len() + (512 - rem), 0);
        }
    }
    tar.resize(tar.len() + 1024, 0);
    tar
}

fn zstd_hook(bytes: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    pagesift_compress::decompress_with_budget(bytes, limit, 1, limit, false).map_err(|e| match e {
        pagesift_compress::Error::TooLarge => Error::TooLarge("decompressed size"),
        pagesift_compress::Error::Unsupported(m) => Error::Unsupported(m.into()),
        pagesift_compress::Error::Corrupt(m) => Error::Malformed(format!("zstd: {m}")),
    })
}

fn text_member(bytes: &[u8], _name: &str, _max_out: usize) -> Result<Option<Converted>, Error> {
    Ok(Some(Converted {
        markdown: String::from_utf8_lossy(bytes).into_owned(),
        ..Default::default()
    }))
}

#[test]
fn deadline_zero_and_memory_cap_enforced() {
    let csv = b"a,b\n1,2\n";
    let err = convert_with_budget(csv, Format::Csv, &Options::default(), 1, 1 << 20, Some(0))
        .unwrap_err();
    assert_eq!(err, Error::Timeout);

    let big_zst = pagesift_compress::compress(&vec![b'x'; 8192], 3);
    let err = convert_with_budget_and_zstd(
        &big_zst,
        Format::Archive,
        &Options::default(),
        1,
        1024,
        None,
        Some(&zstd_hook),
    )
    .unwrap_err();
    assert!(matches!(err, Error::TooLarge(_)));
}

#[test]
fn zstd_hook_handles_single_file_skippable_and_tar_archives() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let tracked_hook = move |bytes: &[u8], limit: usize| {
        calls_ref.fetch_add(1, Ordering::Relaxed);
        zstd_hook(bytes, limit)
    };

    // Single textual file
    let txt_zst = pagesift_compress::compress(b"hello zstd single file", 3);
    let opts = Options {
        member: Some(&text_member),
        ..Default::default()
    };
    let doc = convert_with_budget_and_zstd(
        &txt_zst,
        Format::Archive,
        &opts,
        1,
        1 << 20,
        Some(5_000),
        Some(&tracked_hook),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(doc.parts, 1);
    assert!(doc.markdown.contains("| data.txt | 22 B | converted |"));
    assert!(doc.markdown.contains("hello zstd single file"));

    // Skippable frame + zstd binary payload
    let mut skip_zst = vec![0x50, 0x2A, 0x4D, 0x18, 2, 0, 0, 0, 0xAA, 0xBB];
    skip_zst.extend_from_slice(&pagesift_compress::compress(b"\x00\x01\x02\x03", 3));
    let bin_doc = convert_with_budget_and_zstd(
        &skip_zst,
        Format::Archive,
        &Options::default(),
        1,
        1 << 20,
        None,
        Some(&tracked_hook),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert!(bin_doc.markdown.contains("| data | 4 B | listed |"));

    // USTAR .tar.zst
    let tar = make_ustar_tar(&[("notes/a.txt", b"alpha"), ("notes/b.txt", b"beta")]);
    let tar_zst = pagesift_compress::compress(&tar, 3);
    let tar_doc = convert_with_budget_and_zstd(
        &tar_zst,
        Format::Archive,
        &opts,
        1,
        1 << 20,
        None,
        Some(&tracked_hook),
    )
    .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    assert_eq!(tar_doc.parts, 2);
    assert!(tar_doc.markdown.contains("notes/a.txt"));
    assert!(tar_doc.markdown.contains("alpha"));

    // Malformed zstd payload
    let bad = convert_with_budget_and_zstd(
        &[0x28, 0xB5, 0x2F, 0xFD, 0xFF, 0xFF],
        Format::Archive,
        &Options::default(),
        1,
        1 << 20,
        None,
        Some(&tracked_hook),
    );
    assert!(matches!(bad, Err(Error::Malformed(_))));

    // Limits clamped to memory_cap_bytes
    let tight_opts = Options {
        limits: Limits {
            max_total_bytes: 512 << 20,
            ..Default::default()
        },
        ..Default::default()
    };
    let ok = convert_with_budget_and_zstd(
        &txt_zst,
        Format::Archive,
        &tight_opts,
        1,
        4096,
        None,
        Some(&tracked_hook),
    )
    .unwrap();
    assert!(ok.markdown.contains("data.txt"));
}

#[test]
fn concurrent_zstd_archive_conversion_stress() {
    let tar = Arc::new(pagesift_compress::compress(
        &make_ustar_tar(&[("item.txt", b"concurrent tar content")]),
        3,
    ));
    let single = Arc::new(pagesift_compress::compress(b"concurrent single content", 3));
    let mut handles = Vec::new();
    for tid in 0..6usize {
        let tar = Arc::clone(&tar);
        let single = Arc::clone(&single);
        handles.push(thread::spawn(move || {
            let opts = Options {
                member: Some(&text_member),
                ..Default::default()
            };
            for iter in 0..16usize {
                if (tid + iter) % 2 == 0 {
                    let d = convert_with_budget_and_zstd(
                        &tar,
                        Format::Archive,
                        &opts,
                        1,
                        1 << 20,
                        Some(5_000),
                        Some(&zstd_hook),
                    )
                    .unwrap();
                    assert_eq!(d.parts, 1);
                } else {
                    let d = convert_with_budget_and_zstd(
                        &single,
                        Format::Archive,
                        &opts,
                        1,
                        1 << 20,
                        Some(5_000),
                        Some(&zstd_hook),
                    )
                    .unwrap();
                    assert_eq!(d.parts, 1);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

fn budgeted_text_member(
    bytes: &[u8],
    _name: &str,
    max_out: usize,
) -> Result<Option<Converted>, Error> {
    let mut opts = Options::default();
    opts.limits.max_output_bytes = max_out;
    let text = String::from_utf8_lossy(bytes);
    crate::convert_text(&text, Format::Text, &opts).map(Some)
}

#[test]
fn single_zst_output_budget_matches_yolowdoc_across_limits() {
    let payload_300 = "line1\nline2\nline3\nline4\nline5\n".repeat(10);
    assert_eq!(payload_300.len(), 300);
    let zst_300 = pagesift_compress::compress(payload_300.as_bytes(), 3);
    let zst_12 = pagesift_compress::compress(b"hello world\n", 3);
    let zst_ws = pagesift_compress::compress(b"   \n\t  ", 3);

    for limit in [0usize, 50, 73, 120, usize::MAX] {
        for (label, zst, member_fn) in [
            (
                "300B_budgeted",
                zst_300.as_slice(),
                &budgeted_text_member as _,
            ),
            ("300B_unbudgeted", zst_300.as_slice(), &text_member as _),
            (
                "12B_budgeted",
                zst_12.as_slice(),
                &budgeted_text_member as _,
            ),
            ("12B_unbudgeted", zst_12.as_slice(), &text_member as _),
            ("ws_budgeted", zst_ws.as_slice(), &budgeted_text_member as _),
        ] {
            let mut opts = Options {
                member: Some(member_fn),
                ..Default::default()
            };
            opts.limits.max_output_bytes = limit;

            let expected = crate::convert(zst, Format::Archive, &opts).unwrap();
            let got = convert_with_budget_and_zstd(
                zst,
                Format::Archive,
                &opts,
                1,
                1 << 20,
                None,
                Some(&zstd_hook),
            )
            .unwrap();

            assert!(
                got.markdown.len() <= limit,
                "{label} limit={limit}: len={} > limit",
                got.markdown.len()
            );
            assert_eq!(got.markdown, expected.markdown, "{label} limit={limit}");
            assert_eq!(got.parts, expected.parts, "{label} limit={limit}");
            assert_eq!(got.warnings, expected.warnings, "{label} limit={limit}");
        }
    }

    // Non-empty content with max_output_bytes=0 must not be mislabeled as "empty" when member
    // returned non-empty text, and must truncate final markdown to 0 bytes with warning.
    let mut zero_opts = Options {
        member: Some(&text_member),
        ..Default::default()
    };
    zero_opts.limits.max_output_bytes = 0;
    let zero_doc = convert_with_budget_and_zstd(
        &zst_12,
        Format::Archive,
        &zero_opts,
        1,
        1 << 20,
        None,
        Some(&zstd_hook),
    )
    .unwrap();
    assert_eq!(zero_doc.markdown, "");
    assert_eq!(zero_doc.parts, 1);
    assert!(
        zero_doc
            .warnings
            .iter()
            .any(|w| w.starts_with("output_truncated:"))
    );

    // Unlisted (member: None) single-file .zst must also respect max_output_bytes=0 and 50.
    for limit in [0usize, 50, 73] {
        let mut listed_opts = Options::default();
        listed_opts.limits.max_output_bytes = limit;
        let expected = crate::convert(&zst_12, Format::Archive, &listed_opts).unwrap();
        let got = convert_with_budget_and_zstd(
            &zst_12,
            Format::Archive,
            &listed_opts,
            1,
            1 << 20,
            None,
            Some(&zstd_hook),
        )
        .unwrap();
        assert!(got.markdown.len() <= limit);
        assert_eq!(got.markdown, expected.markdown);
        assert_eq!(got.warnings, expected.warnings);
    }
}

#[test]
fn single_zst_multibyte_utf8_truncation_boundaries() {
    let multiline = "中文🚀界\n第二行测试🎉\n第三行abc\n";
    let single_line = "一二三四五六七八九十🚀甲乙丙丁";
    for (label, raw) in [
        ("multiline_utf8", multiline.as_bytes()),
        ("single_line_utf8", single_line.as_bytes()),
    ] {
        let zst = pagesift_compress::compress(raw, 3);
        let mut limits = vec![0usize, 1, 2, 3, 50, 73, 120];
        limits.extend(85usize..=135);
        for limit in limits {
            let mut opts = Options {
                member: Some(&text_member),
                ..Default::default()
            };
            opts.limits.max_output_bytes = limit;
            let expected = crate::convert(&zst, Format::Archive, &opts).unwrap();
            let got = convert_with_budget_and_zstd(
                &zst,
                Format::Archive,
                &opts,
                1,
                1 << 20,
                None,
                Some(&zstd_hook),
            )
            .unwrap();
            assert!(got.markdown.len() <= limit, "{label} limit={limit}");
            assert_eq!(got.markdown, expected.markdown, "{label} limit={limit}");
            assert_eq!(got.parts, expected.parts, "{label} limit={limit}");
            assert_eq!(got.warnings, expected.warnings, "{label} limit={limit}");
        }
    }
}

#[test]
fn single_zst_tight_memory_cap_enforces_output_and_decompress_limits() {
    let zst_12 = pagesift_compress::compress(b"hello world\n", 3);
    let opts = Options {
        member: Some(&text_member),
        ..Default::default()
    };

    for cap in [50usize, 73, 120] {
        let mut expected_opts = opts.clone();
        expected_opts.limits.max_output_bytes = cap;
        expected_opts.limits.max_total_bytes = cap as u64;
        let expected = crate::convert(&zst_12, Format::Archive, &expected_opts).unwrap();

        let got = convert_with_budget_and_zstd(
            &zst_12,
            Format::Archive,
            &opts,
            1,
            cap,
            None,
            Some(&zstd_hook),
        )
        .unwrap();
        assert!(got.markdown.len() <= cap, "cap={cap}");
        assert_eq!(got.markdown, expected.markdown, "cap={cap}");
        assert_eq!(got.warnings, expected.warnings, "cap={cap}");
    }

    // Tight cap equal to decompressed size (12 B): decompresses cleanly and caps output to <= 12 B.
    let doc_12 = convert_with_budget_and_zstd(
        &zst_12,
        Format::Archive,
        &opts,
        1,
        12,
        None,
        Some(&zstd_hook),
    )
    .unwrap();
    assert!(doc_12.markdown.len() <= 12);
    assert!(
        doc_12
            .warnings
            .iter()
            .any(|w| w.starts_with("output_truncated:"))
    );

    // Tight cap smaller than decompressed size (4 B < 12 B): decompression itself is rejected.
    let err = convert_with_budget_and_zstd(
        &zst_12,
        Format::Archive,
        &opts,
        1,
        4,
        None,
        Some(&zstd_hook),
    )
    .unwrap_err();
    assert!(matches!(err, Error::TooLarge("decompressed size")));
}
