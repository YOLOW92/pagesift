use std::thread;

use crate::{Alphabet, Codec, STANDARD, encode_data_url, encode_data_url_into, encode_into_string};

#[test]
fn yolow64_parallel_feature_is_disabled() {
    assert!(crate::assert_yolow64_parallel_disabled());
}

#[test]
fn encode_into_string_matches_encode_to_string_across_boundaries() {
    let url_nopad = Codec {
        alphabet: Alphabet::UrlSafe,
        padding: false,
        ignore_whitespace: false,
    };
    let lengths = [0usize, 1, 2, 3, 4, 15, 16, 31, 63, 64, 65, 128, 255, 1024];
    for len in lengths {
        let input: Vec<u8> = (0..len).map(|i| (i * 17 + 5) as u8).collect();
        for codec in [STANDARD, url_nopad] {
            let expected = codec.encode_to_string(&input).unwrap();
            let mut out = String::from("前缀:");
            let written = encode_into_string(codec, &input, &mut out).unwrap();
            assert_eq!(written, expected.len());
            assert_eq!(out, format!("前缀:{expected}"));
            assert_eq!(codec.decode_to_vec(expected.as_bytes()).unwrap(), input);
        }
    }
}

#[test]
fn encode_data_url_into_matches_encode_data_url() {
    for mime in ["", "text/plain", "image/png;charset=utf-8"] {
        for input in [b"".as_slice(), b"a", b"ab", b"hello base64 world!"] {
            let expected = encode_data_url(mime, input).unwrap();
            let mut out = String::from("src=");
            let written = encode_data_url_into(mime, input, &mut out).unwrap();
            assert_eq!(written, expected.len());
            assert_eq!(out, format!("src={expected}"));
        }
    }
}

#[test]
fn concurrent_encode_into_string_stress() {
    let mut handles = Vec::new();
    for tid in 0..8usize {
        handles.push(thread::spawn(move || {
            let mut buf = String::new();
            for iter in 0..64usize {
                buf.clear();
                buf.push_str("hdr:");
                let input: Vec<u8> = (0..(iter * 19 + tid)).map(|x| x as u8).collect();
                let n = encode_into_string(STANDARD, &input, &mut buf).unwrap();
                let encoded = &buf["hdr:".len()..];
                assert_eq!(encoded.len(), n);
                assert_eq!(STANDARD.decode_to_vec(encoded.as_bytes()).unwrap(), input);
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}
