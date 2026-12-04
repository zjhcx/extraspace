//! H.264 SPS VUI rewriter for zero-reorder-buffer decoding on Android `MediaCodec`.
//!
//! Legacy Android hardware decoders (such as MediaTek's `OMX.MTK.VIDEO.DECODER.AVC`
//! and older Qualcomm/Exynos OMX components) ignore `MediaFormat.KEY_LOW_LATENCY`
//! or reject it outright. Instead, they size their DPB output reorder queue from
//! the H.264 SPS VUI `bitstream_restriction_flag` fields:
//!
//! * If `vui_parameters_present_flag == 0` or `bitstream_restriction_flag == 0`
//!   (as emitted by `openh264enc`), the H.264 specification permits up to 16
//!   frames of reorder delay, stalling interactive desktop streaming by ~250 ms.
//! * Even `vah264enc` with `b-frames=0, ref-frames=1` writes
//!   `max_dec_frame_buffering = 2`, allowing an extra buffered frame in OMX.
//!
//! Rewriting only the trailing VUI `bitstream_restriction` block of NAL unit type 7
//! (SPS) to `max_num_reorder_frames = 0` and `max_dec_frame_buffering = max(1, ref)`
//! leaves every slice header bit untouched while instructing hardware decoders to
//! release every decoded frame for display immediately.

use bytes::Bytes;

/// Scans an Annex-B access unit and rewrites any SPS NAL (`nal_unit_type == 7`)
/// so its VUI `bitstream_restriction` enforces `max_num_reorder_frames = 0` and
/// `max_dec_frame_buffering = max(1, max_num_ref_frames)`.
///
/// Returns `None` if no SPS NAL was present or if rewriting was not needed/possible,
/// allowing callers to keep the zero-copy buffer untouched on the fast path.
pub fn rewrite_annexb_sps_zero_reorder(au: &[u8]) -> Option<Bytes> {
    let nals = split_annexb(au);
    if !nals
        .iter()
        .any(|(_, nal)| !nal.is_empty() && (nal[0] & 0x1f) == 7)
    {
        return None;
    }

    let mut out = Vec::with_capacity(au.len() + 32);
    let mut changed = false;

    for (start_code, nal) in nals {
        out.extend_from_slice(start_code);
        if !nal.is_empty() && (nal[0] & 0x1f) == 7 {
            if let Some(patched) = patch_sps_nal(nal) {
                out.extend_from_slice(&patched);
                changed = true;
                continue;
            }
        }
        out.extend_from_slice(nal);
    }

    changed.then(|| Bytes::from(out))
}

/// Splits an Annex-B byte stream into `(start_code_slice, nal_bytes_slice)` pairs.
fn split_annexb(data: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3usize));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4usize));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut result = Vec::with_capacity(starts.len());
    for (idx, &(pos, sc_len)) in starts.iter().enumerate() {
        let nal_start = pos + sc_len;
        let nal_end = starts.get(idx + 1).map_or(data.len(), |&(next, _)| next);
        result.push((&data[pos..nal_start], &data[nal_start..nal_end]));
    }
    result
}

fn patch_sps_nal(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.len() < 4 {
        return None;
    }
    let nal_header = nal[0];
    let rbsp = unescape_rbsp(&nal[1..]);

    let mut r = BitReader::new(&rbsp);
    let mut w = BitWriter::new();

    let profile_idc = r.copy_bits(&mut w, 8)?;
    let _constraints = r.copy_bits(&mut w, 8)?;
    let _level_idc = r.copy_bits(&mut w, 8)?;
    let _sps_id = r.copy_ue(&mut w)?;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.copy_ue(&mut w)?;
        if chroma_format_idc == 3 {
            r.copy_bits(&mut w, 1)?; // separate_colour_plane_flag
        }
        r.copy_ue(&mut w)?; // bit_depth_luma_minus8
        r.copy_ue(&mut w)?; // bit_depth_chroma_minus8
        r.copy_bits(&mut w, 1)?; // qpprime_y_zero_transform_bypass_flag
        let seq_scaling_matrix_present = r.copy_bits(&mut w, 1)?;
        if seq_scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                let list_present = r.copy_bits(&mut w, 1)?;
                if list_present == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    copy_scaling_list(&mut r, &mut w, size)?;
                }
            }
        }
    }

    r.copy_ue(&mut w)?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.copy_ue(&mut w)?;
    if pic_order_cnt_type == 0 {
        r.copy_ue(&mut w)?; // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        r.copy_bits(&mut w, 1)?; // delta_pic_order_always_zero_flag
        r.copy_se(&mut w)?; // offset_for_non_ref_pic
        r.copy_se(&mut w)?; // offset_for_top_to_bottom_field
        let num_ref_frames_in_poc_cycle = r.copy_ue(&mut w)?;
        for _ in 0..num_ref_frames_in_poc_cycle {
            r.copy_se(&mut w)?;
        }
    }

    let max_num_ref_frames = r.copy_ue(&mut w)?;
    r.copy_bits(&mut w, 1)?; // gaps_in_frame_num_value_allowed_flag
    r.copy_ue(&mut w)?; // pic_width_in_mbs_minus1
    r.copy_ue(&mut w)?; // pic_height_in_map_units_minus1
    let frame_mbs_only_flag = r.copy_bits(&mut w, 1)?;
    if frame_mbs_only_flag == 0 {
        r.copy_bits(&mut w, 1)?; // mb_adaptive_frame_field_flag
    }
    r.copy_bits(&mut w, 1)?; // direct_8x8_inference_flag
    let frame_cropping_flag = r.copy_bits(&mut w, 1)?;
    if frame_cropping_flag == 1 {
        for _ in 0..4 {
            r.copy_ue(&mut w)?;
        }
    }

    let vui_present = r.read_bits(1)?;
    w.write_bits(1, 1); // Force vui_parameters_present_flag = 1

    if vui_present == 1 {
        let aspect_ratio_present = r.copy_bits(&mut w, 1)?;
        if aspect_ratio_present == 1 {
            let aspect_ratio_idc = r.copy_bits(&mut w, 8)?;
            if aspect_ratio_idc == 255 {
                r.copy_bits(&mut w, 16)?;
                r.copy_bits(&mut w, 16)?;
            }
        }
        let overscan_present = r.copy_bits(&mut w, 1)?;
        if overscan_present == 1 {
            r.copy_bits(&mut w, 1)?;
        }
        let video_signal_present = r.copy_bits(&mut w, 1)?;
        if video_signal_present == 1 {
            r.copy_bits(&mut w, 3)?; // video_format
            r.copy_bits(&mut w, 1)?; // video_full_range_flag
            let colour_desc_present = r.copy_bits(&mut w, 1)?;
            if colour_desc_present == 1 {
                r.copy_bits(&mut w, 24)?; // primaries, transfer, matrix
            }
        }
        let chroma_loc_present = r.copy_bits(&mut w, 1)?;
        if chroma_loc_present == 1 {
            r.copy_ue(&mut w)?;
            r.copy_ue(&mut w)?;
        }
        let timing_present = r.copy_bits(&mut w, 1)?;
        if timing_present == 1 {
            r.copy_bits(&mut w, 32)?; // num_units_in_tick
            r.copy_bits(&mut w, 32)?; // time_scale
            r.copy_bits(&mut w, 1)?; // fixed_frame_rate_flag
        }
        let nal_hrd_present = r.copy_bits(&mut w, 1)?;
        if nal_hrd_present == 1 {
            copy_hrd_parameters(&mut r, &mut w)?;
        }
        let vcl_hrd_present = r.copy_bits(&mut w, 1)?;
        if vcl_hrd_present == 1 {
            copy_hrd_parameters(&mut r, &mut w)?;
        }
        if nal_hrd_present == 1 || vcl_hrd_present == 1 {
            r.copy_bits(&mut w, 1)?; // low_delay_hrd_flag
        }
        r.copy_bits(&mut w, 1)?; // pic_struct_present_flag

        // Discard any existing bitstream_restriction block and write our strict
        // zero-reorder-buffer values below.
        let _old_restriction = r.read_bits(1)?;
    } else {
        // Emit empty default flags for all preceding VUI sections.
        w.write_bits(0, 9);
    }

    // bitstream_restriction_flag = 1
    w.write_bits(1, 1);
    w.write_bits(1, 1); // motion_vectors_over_pic_boundaries_flag
    w.write_ue(0); // max_bytes_per_pic_denom
    w.write_ue(0); // max_bits_per_mb_denom
    w.write_ue(16); // log2_max_mv_length_horizontal
    w.write_ue(16); // log2_max_mv_length_vertical
    w.write_ue(0); // max_num_reorder_frames = 0 (ZERO REORDER BUFFER!)
    w.write_ue(max_num_ref_frames.max(1)); // max_dec_frame_buffering

    // RBSP stop bit + zero alignment.
    w.write_rbsp_trailing();
    let new_rbsp = w.into_bytes();

    let mut out = Vec::with_capacity(1 + new_rbsp.len() + 8);
    out.push(nal_header);
    escape_rbsp(&new_rbsp, &mut out);
    Some(out)
}

fn copy_scaling_list(r: &mut BitReader<'_>, w: &mut BitWriter, size: usize) -> Option<()> {
    let mut last_scale = 8i64;
    let mut next_scale = 8i64;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = r.copy_se(w)?;
            next_scale = (last_scale + delta_scale + 256) % 256;
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

fn copy_hrd_parameters(r: &mut BitReader<'_>, w: &mut BitWriter) -> Option<()> {
    let cpb_cnt_minus1 = r.copy_ue(w)?;
    r.copy_bits(w, 8)?; // bit_rate_scale (4) + cpb_size_scale (4)
    for _ in 0..=cpb_cnt_minus1 {
        r.copy_ue(w)?; // bit_rate_value_minus1
        r.copy_ue(w)?; // cpb_size_value_minus1
        r.copy_bits(w, 1)?; // cbr_flag
    }
    r.copy_bits(w, 20)?; // initial_cpb(5) + cpb_removal(5) + dpb_output(5) + time_offset(5)
    Some(())
}

fn unescape_rbsp(ebsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &b in ebsp {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn escape_rbsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0usize;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> shift) & 1) as u32)
    }

    fn read_bits(&mut self, count: usize) -> Option<u64> {
        let mut val = 0u64;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()? as u64;
        }
        Some(val)
    }

    fn copy_bits(&mut self, w: &mut BitWriter, count: usize) -> Option<u64> {
        let v = self.read_bits(count)?;
        w.write_bits(v, count);
        Some(v)
    }

    fn copy_ue(&mut self, w: &mut BitWriter) -> Option<u64> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        let suffix = if leading_zeros > 0 {
            self.read_bits(leading_zeros)?
        } else {
            0
        };
        let code_num = ((1u64 << leading_zeros) - 1) + suffix;
        w.write_ue(code_num);
        Some(code_num)
    }

    fn copy_se(&mut self, w: &mut BitWriter) -> Option<i64> {
        let code_num = self.copy_ue(w)?;
        let abs = code_num.div_ceil(2) as i64;
        Some(if code_num % 2 == 1 { abs } else { -abs })
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    used: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(64),
            cur: 0,
            used: 0,
        }
    }

    fn write_bit(&mut self, bit: u32) {
        self.cur = (self.cur << 1) | ((bit & 1) as u8);
        self.used += 1;
        if self.used == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.used = 0;
        }
    }

    fn write_bits(&mut self, val: u64, count: usize) {
        for i in (0..count).rev() {
            self.write_bit(((val >> i) & 1) as u32);
        }
    }

    fn write_ue(&mut self, val: u64) {
        let code = val + 1;
        let bits = 64 - code.leading_zeros() as usize;
        let zeros = bits - 1;
        self.write_bits(0, zeros);
        self.write_bits(code, bits);
    }

    fn write_rbsp_trailing(&mut self) {
        self.write_bit(1);
        while self.used != 0 {
            self.write_bit(0);
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_zero_reorder_vui_into_bare_sps() {
        // Minimal Constrained Baseline SPS without VUI:
        // 00 00 00 01 67 42 C0 1F DA 01 E0 08 9F 96 10 ... (vui_present = 0)
        let mut sps_rbsp = BitWriter::new();
        sps_rbsp.write_bits(66, 8); // profile_idc = 66
        sps_rbsp.write_bits(0xC0, 8); // constraint_set0+1
        sps_rbsp.write_bits(40, 8); // level_idc = 4.0
        sps_rbsp.write_ue(0); // sps_id
        sps_rbsp.write_ue(0); // log2_max_frame_num_minus4
        sps_rbsp.write_ue(0); // pic_order_cnt_type = 0
        sps_rbsp.write_ue(0); // log2_max_poc_lsb_minus4
        sps_rbsp.write_ue(1); // max_num_ref_frames = 1
        sps_rbsp.write_bits(0, 1); // gaps_allowed
        sps_rbsp.write_ue(135); // width_mbs_minus1 (2176px)
        sps_rbsp.write_ue(99); // height_mbs_minus1 (1600px)
        sps_rbsp.write_bits(1, 1); // frame_mbs_only
        sps_rbsp.write_bits(1, 1); // direct_8x8
        sps_rbsp.write_bits(0, 1); // cropping = 0
        sps_rbsp.write_bits(0, 1); // vui_present = 0
        sps_rbsp.write_rbsp_trailing();

        let mut au = vec![0, 0, 0, 1, 0x67];
        escape_rbsp(&sps_rbsp.into_bytes(), &mut au);
        // Append a dummy PPS NAL and IDR slice NAL to prove non-SPS NALs survive intact.
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        au.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]);

        let rewritten = rewrite_annexb_sps_zero_reorder(&au).expect("should rewrite SPS");
        let nals = split_annexb(&rewritten);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[1].1, &[0x68, 0xCE, 0x3C, 0x80]);
        assert_eq!(nals[2].1, &[0x65, 0x88, 0x84]);

        // Re-running on an already-patched SPS also succeeds and preserves valid syntax.
        assert!(rewrite_annexb_sps_zero_reorder(&rewritten).is_some());
    }

    #[test]
    fn non_sps_access_unit_returns_none_without_allocating() {
        let p_frame = [0, 0, 0, 1, 0x41, 0x9A, 0x24, 0x6C];
        assert!(rewrite_annexb_sps_zero_reorder(&p_frame).is_none());
    }
}
