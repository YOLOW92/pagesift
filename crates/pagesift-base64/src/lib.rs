//! PageSift 的 Base64 编解码层，直接重导出 [`yolow64`]。
//!
//! ```
//! let s = pagesift_base64::STANDARD.encode_to_string(b"hello").unwrap();
//! assert_eq!(s, "aGVsbG8=");
//! assert_eq!(pagesift_base64::STANDARD.decode_to_vec(s.as_bytes()).unwrap(), b"hello");
//! ```

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

#[allow(unsafe_code)]
mod fast_buf;

pub use fast_buf::{encode_data_url_into, encode_into_string};
pub use yolow64::*;

/// Compile-time guard: `yolow64`'s `parallel` feature must remain disabled so Base64 encoding
/// never spawns its own thread pool inside `pagesift-flow::cpu::Pool`. If `yolow64/parallel` is
/// ever enabled, `Codec::encode_parallel` becomes an inherent method with a different signature
/// and triggers a compile-time type error here.
#[allow(dead_code)]
pub(crate) fn assert_yolow64_parallel_disabled() -> bool {
    trait NoParallelFeature {
        fn encode_parallel(&self) -> bool {
            true
        }
    }
    impl NoParallelFeature for yolow64::Codec {}
    yolow64::STANDARD.encode_parallel()
}

#[cfg(test)]
mod m1_2b_tests;
