//! Zero-copy `String` spare-capacity adapters for `yolow64::Codec`.

use crate::{Codec, Error, STANDARD};

/// [协议] RFC 2397 `data:` scheme prefix length (`"data:"` = 5 bytes).
const DATA_URL_SCHEME_LEN: usize = 5;
/// [协议] RFC 2397 `;base64,` media parameter marker length (`";base64,"` = 8 bytes).
const DATA_URL_BASE64_MARKER_LEN: usize = 8;

/// Appends Base64-encoded `input` directly into `out`'s spare capacity without an intermediate
/// heap allocation, returning the number of bytes appended.
pub fn encode_into_string(codec: Codec, input: &[u8], out: &mut String) -> Result<usize, Error> {
    let len = codec.encoded_len(input.len()).ok_or(Error::InvalidLength)?;
    let start = out.len();
    start.checked_add(len).ok_or(Error::InvalidLength)?;

    // SAFETY: We only append valid Base64 ASCII bytes (`<= 0x7F`) into `vec`'s spare capacity
    // and only advance `vec`'s length via `set_len` after `encode_into_uninit` succeeds and
    // initializes all `written == len` bytes. On error or panic, `vec.len()` stays `start`,
    // preserving valid UTF-8.
    let vec = unsafe { out.as_mut_vec() };
    vec.reserve(len);
    let spare = &mut vec.spare_capacity_mut()[..len];
    let written = codec.encode_into_uninit(input, spare)?;
    if written != len {
        return Err(Error::OutputTooSmall);
    }
    // SAFETY:
    // 1. `vec.reserve(len)` guarantees `spare_capacity_mut().len() >= len`.
    // 2. `codec.encode_into_uninit` wrote and initialized `written == len` bytes in `spare[..written]`.
    // 3. `yolow64::Codec` exclusively emits ASCII bytes `[A-Za-z0-9+/\-_=]`, all `<= 0x7F`, so
    //    `vec[..start + written]` remains strictly valid UTF-8.
    unsafe { vec.set_len(start + written) };
    Ok(written)
}

/// Appends an RFC 2397 `data:<mime>;base64,<payload>` URL directly into `out`, returning the
/// total number of bytes appended.
pub fn encode_data_url_into(mime: &str, input: &[u8], out: &mut String) -> Result<usize, Error> {
    let enc_len = STANDARD
        .encoded_len(input.len())
        .ok_or(Error::InvalidLength)?;
    let total = DATA_URL_SCHEME_LEN
        .checked_add(mime.len())
        .and_then(|n| n.checked_add(DATA_URL_BASE64_MARKER_LEN))
        .and_then(|n| n.checked_add(enc_len))
        .ok_or(Error::InvalidLength)?;
    out.len().checked_add(total).ok_or(Error::InvalidLength)?;
    out.reserve(total);
    out.push_str("data:");
    out.push_str(mime);
    out.push_str(";base64,");
    encode_into_string(STANDARD, input, out)?;
    Ok(total)
}
