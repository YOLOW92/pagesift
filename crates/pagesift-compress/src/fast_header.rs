//! RFC 8878 single-frame `Frame_Content_Size` unaligned header reader for pre-allocation hints.

/// [协议] RFC 8878 §3.1.1 Zstandard frame magic number (little-endian `0xFD2F_B528`).
const ZSTD_MAGIC: u32 = 0xFD2F_B528;

/// [协议] RFC 8878 §3.1.1.1.1 minimum single-frame header with FCS: 4B magic + 1B FHD + 1B FCS = 6B.
const MIN_FCS_HEADER_LEN: usize = 6;

/// [协议] RFC 8878 §3.1.1.1.1 Frame_Header_Descriptor bit masks and field shifts.
const FHD_FCS_SHIFT: u8 = 6;
const FHD_SINGLE_SEGMENT: u8 = 0x20; // [协议]
const FHD_UNUSED_BIT: u8 = 0x10; // [协议]
const FHD_RESERVED_BIT: u8 = 0x08; // [协议]
const FHD_DICT_ID_MASK: u8 = 0x03; // [协议]

/// [协议] RFC 8878 §3.1.1.1 offset right after 4B magic + 1B Frame_Header_Descriptor.
const HEADER_DESC_END: usize = 5;

/// [协议] RFC 8878 §3.1.1.1.4 bias added to 2-byte Frame_Content_Size values.
const FCS_TWO_BYTE_BIAS: u64 = 256;

/// [策略] 单帧预分配相对输入长度的最大倍率上限（256x），阻止畸形帧头声明超大 `Frame_Content_Size` 触发 OOM。
const PREALLOC_BOMB_RATIO: usize = 256;

/// Reads a single-frame Zstandard `Frame_Content_Size` hint safely for preallocation.
///
/// Returns `0` for skippable frames, dict-id frames, reserved/unused descriptor bits,
/// unknown FCS, truncated headers, or when `fcs > max_out` (so callers let `yolowzstd`
/// reject oversized streams without upfront allocation).
#[inline]
pub(crate) fn prealloc_hint(data: &[u8], max_out: usize) -> usize {
    if max_out == 0 || data.len() < MIN_FCS_HEADER_LEN {
        return 0;
    }
    let p = data.as_ptr();
    // SAFETY: `data.len() >= MIN_FCS_HEADER_LEN (6)` guarantees offsets `0..4` and `4` are
    // strictly within `data`'s allocated slice; `read_unaligned` handles arbitrary alignment.
    let magic = u32::from_le(unsafe { (p as *const u32).read_unaligned() });
    if magic != ZSTD_MAGIC {
        return 0;
    }
    // SAFETY: `4 < 6 <= data.len()`, so `p.add(4)` is in bounds.
    let fd = unsafe { *p.add(4) }; // [协议] Frame_Header_Descriptor byte index

    let fcs_flag = fd >> FHD_FCS_SHIFT;
    let single = (fd & FHD_SINGLE_SEGMENT) != 0;
    let unused = (fd & FHD_UNUSED_BIT) != 0;
    let reserved = (fd & FHD_RESERVED_BIT) != 0;
    let did_flag = fd & FHD_DICT_ID_MASK;

    if unused || reserved || did_flag != 0 || (fcs_flag == 0 && !single) {
        return 0;
    }

    // [协议] RFC 8878 §3.1.1.1.1 FCS_Field_Size mapping: 0(single)->1, 1->2, 2->4, 3->8.
    let fcs_len = match fcs_flag {
        0 => 1,
        1 => 2,
        2 => 4, // [协议] 32-bit FCS
        _ => 8, // [协议] 64-bit FCS
    };
    let fcs_off = HEADER_DESC_END + usize::from(!single);
    if fcs_off + fcs_len > data.len() {
        return 0;
    }

    // SAFETY: `fcs_off + fcs_len <= data.len()` guarantees `p.add(fcs_off)` has at least
    // `fcs_len` readable bytes within `data`; `read_unaligned` allows unaligned byte slices.
    let fcs: u64 = unsafe {
        let fp = p.add(fcs_off);
        match fcs_len {
            1 => u64::from(*fp),
            2 => u64::from(u16::from_le((fp as *const u16).read_unaligned())) + FCS_TWO_BYTE_BIAS,
            4 => u64::from(u32::from_le((fp as *const u32).read_unaligned())), // [协议] 4B FCS
            _ => u64::from_le((fp as *const u64).read_unaligned()),
        }
    };

    if fcs > max_out as u64 {
        return 0;
    }
    let bomb_cap = data.len().saturating_mul(PREALLOC_BOMB_RATIO);
    (fcs as usize).min(max_out).min(bomb_cap)
}
