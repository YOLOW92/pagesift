use pagesift_extract::bm25::{Bm25Options, bm25_scores, tokenize};
use pagesift_extract::chunk::tokenizer_cache::{collect_tokens, count_range};
use pagesift_extract::chunk::{TokenIndex, token_spans};
use pagesift_extract::context::{analyze_text, sketch_similarity, tokenize_unified::SKETCH_DIM};
use pagesift_extract::{Query, QueryFilterOptions, filter_markdown_by_query};

#[test]
fn chunk_fast_scan_all_lengths_misaligned_and_whitespace_parity() {
    assert_eq!(collect_tokens(""), (vec![], vec![]));
    assert_eq!(token_spans("").count(), 0);
    assert!(TokenIndex::new("").is_empty());

    let ws_only = " \t\n\x0b\x0c\r";
    assert_eq!(collect_tokens(ws_only), (vec![], vec![]));
    assert_eq!(token_spans(ws_only).count(), 0);

    for len in 1..=65 {
        let mut s = String::with_capacity(len);
        for i in 0..len {
            s.push(match i % 9 {
                0 => ' ',
                1 => '\t',
                2 => '\n',
                3 => '\x0b',
                4 => '\x0c',
                5 => '\r',
                _ => (b'a' + (i as u8 % 26)) as char,
            });
        }
        let (st, en) = collect_tokens(&s);
        let spans: Vec<(usize, usize)> = token_spans(&s).map(|r| (r.start, r.end)).collect();
        let pairs: Vec<(usize, usize)> = st.iter().copied().zip(en.iter().copied()).collect();
        assert_eq!(pairs, spans, "len={len}");
        let idx = TokenIndex::new(&s);
        assert_eq!(idx.starts, st, "TokenIndex len={len}");
        assert_eq!(idx.count_range(&s, 0..s.len()), st.len());

        for off in 1..=3.min(len) {
            if s.is_char_boundary(off) {
                let sub = &s[off..];
                let (st2, en2) = collect_tokens(sub);
                let sp2: Vec<(usize, usize)> = token_spans(sub).map(|r| (r.start, r.end)).collect();
                let p2: Vec<(usize, usize)> =
                    st2.iter().copied().zip(en2.iter().copied()).collect();
                assert_eq!(p2, sp2, "len={len} off={off}");
            }
        }
    }

    // Mixed ASCII, non-CJK UTF-8, NBSP, CJK and Ext-B, cross-32B boundary word
    let mixed = "fooé\u{00A0}bar_0123456789abcdef0123456789abcdef 中文\u{20000}café\x0b\x0cend";
    let (st, en) = collect_tokens(mixed);
    let toks: Vec<&str> = st
        .iter()
        .zip(en.iter())
        .map(|(&a, &b)| &mixed[a..b])
        .collect();
    assert_eq!(
        toks,
        vec![
            "fooé",
            "bar_0123456789abcdef0123456789abcdef",
            "中",
            "文",
            "\u{20000}",
            "café",
            "end",
        ]
    );
}

#[test]
fn bm25_and_relevance_fast_paths_edge_cases_and_concurrency() {
    let toks = tokenize("Hello WORLD fooé foo中 中文测试 The AND", true);
    assert_eq!(
        toks,
        vec![
            "hello", "world", "fooé", "foo", "中", "中文", "文测", "测试"
        ]
    );

    // Verify `term_matches` boundary: 4-char "abcd" vs "abce" MUST NOT match, while "polici" vs "policy" matches
    let q = Query::new("abcd pricing policy car");
    assert_eq!(q.hit_mask("abce"), 0);
    assert_ne!(q.hit_mask("abcd"), 0);
    assert_ne!(q.hit_mask("price"), 0);
    assert_ne!(q.hit_mask("policies"), 0);
    let q_car = Query::new("car");
    assert_eq!(q_car.hit_mask("cart"), 0);
    assert_ne!(q_car.hit_mask("car"), 0);

    let blocks = [
        "# Pricing Guide\n\nEnterprise pricing policy details for API tokens.",
        "Unrelated filler paragraph about weather.",
    ];
    let scores = bm25_scores(&blocks, "pricing policy", &Bm25Options::default());
    assert!(scores[0] > scores[1]);

    let filtered = filter_markdown_by_query(
        "# Heading\n\nDetailed pricing policy section.\n\n## Other\n\nNothing here.",
        "pricing policy",
        &QueryFilterOptions::default(),
    );
    assert!(filtered.markdown.contains("Detailed pricing policy"));

    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                assert_eq!(
                    tokenize("AlphaBetaGamma0123456789 fooé 中文", true),
                    vec!["alphabetagamma0123456789", "fooé", "中文"]
                );
                assert_eq!(q.hit_mask("abce"), 0);
            });
        }
    });
}

#[test]
fn sketch_similarity_edge_cases() {
    let f1 = analyze_text("Rust SIMD vectorized scanner performance");
    let f2 = analyze_text("Rust SIMD vectorized scanner throughput");
    let sim = sketch_similarity(&f1.sketch, &f2.sketch);
    assert!(sim > 0.5 && sim <= 1.0);

    let zero = [0.0f32; SKETCH_DIM];
    assert_eq!(sketch_similarity(&zero, &f1.sketch), 0.0);

    let mut nan_s = [0.0f32; SKETCH_DIM];
    nan_s[3] = f32::NAN;
    assert_eq!(sketch_similarity(&nan_s, &f1.sketch), 0.0);

    let mut inf_s = [0.0f32; SKETCH_DIM];
    inf_s[7] = f32::INFINITY;
    assert_eq!(sketch_similarity(&inf_s, &f1.sketch), 0.0);

    let mut big = [1e30f32; SKETCH_DIM];
    big[0] = 1e30;
    assert_eq!(sketch_similarity(&big, &big), 0.0); // Inf clamped to 0.0 via is_finite()
}

#[test]
fn count_range_exhaustive_utf8_and_bounds() {
    let cases = ["", "fooé bar", "中文", "\u{00A0}\u{3000}é\u{20000}x"];
    for s in cases {
        let idx = TokenIndex::new(s);
        let spans: Vec<_> = token_spans(s).collect();
        for start in 0..=s.len() + 2 {
            for end in 0..=s.len() + 2 {
                let got = count_range(s, &idx.starts, start..end);
                assert_eq!(
                    idx.count_range(s, start..end),
                    got,
                    "s={s:?} {start}..{end}"
                );
                if start >= end || start >= s.len() {
                    assert_eq!(got, 0, "empty/inverted/past-end s={s:?} {start}..{end}");
                } else if s.is_char_boundary(start) && (end >= s.len() || s.is_char_boundary(end)) {
                    let expected = spans
                        .iter()
                        .filter(|r| r.start < end && r.end > start)
                        .count();
                    assert_eq!(got, expected, "valid bounds s={s:?} {start}..{end}");
                }
            }
        }
    }

    // Challenger's exact mid-UTF-8 reproducers
    let foo_idx = TokenIndex::new("fooé bar");
    assert_eq!(count_range("fooé bar", &foo_idx.starts, 4..8), 2);
    let cjk_idx = TokenIndex::new("中文");
    assert_eq!(count_range("中文", &cjk_idx.starts, 1..6), 1);
}
