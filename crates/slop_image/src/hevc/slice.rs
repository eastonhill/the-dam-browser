//! Slice segment header (H.265 7.3.6.1).

use super::bits::BitReader;
use super::params::{Pps, Sps, skip_st_ref_pic_set};
use crate::ImageError;

const BAD: ImageError = ImageError::Invalid("HEVC slice header");

/// The fields of an independent slice segment header that dependent
/// segments inherit.
#[derive(Clone, Debug, Default)]
pub(super) struct SliceHeader {
    pub sao_luma: bool,
    pub sao_chroma: bool,
    pub qp_y: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub cu_chroma_qp_offset_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub loop_filter_across_slices: bool,
}

/// What one slice segment header says.
pub(super) struct SegmentHeader {
    pub first_in_pic: bool,
    pub dependent: bool,
    pub address: u32,
    /// None for dependent segments.
    pub slice: Option<SliceHeader>,
    /// Byte offset of the slice segment data in the RBSP.
    pub data_offset: usize,
}

fn check(cond: bool) -> Result<(), ImageError> {
    if cond { Ok(()) } else { Err(BAD) }
}

/// Only the PPS id, which is needed to find the parameter sets.
pub(super) fn peek_pps_id(rbsp: &[u8], nal_type: u8) -> u32 {
    let mut r = BitReader::new(rbsp);
    r.skip(1);
    if (16..=23).contains(&nal_type) {
        r.skip(1);
    }
    r.ue()
}

/// `rbsp` starts after the two-byte NAL unit header.
pub(super) fn parse(rbsp: &[u8], nal_type: u8, sps: &Sps, pps: &Pps) -> Result<SegmentHeader, ImageError> {
    let mut r = BitReader::new(rbsp);
    let first_in_pic = r.flag();
    if (16..=23).contains(&nal_type) {
        r.skip(1); // no_output_of_prior_pics_flag
    }
    r.ue(); // slice_pic_parameter_set_id: the caller looked it up with peek_pps_id
    let mut dependent = false;
    let mut address = 0;
    if !first_in_pic {
        if pps.dependent_slice_segments_enabled {
            dependent = r.flag();
        }
        let ctbs = sps.pic_width_in_ctbs * sps.pic_height_in_ctbs;
        let bits = 32 - (ctbs - 1).leading_zeros();
        address = r.bits(bits);
        check(address < ctbs)?;
    }
    let mut slice = None;
    if !dependent {
        r.skip(pps.num_extra_slice_header_bits as usize);
        let slice_type = r.ue();
        if slice_type != 2 {
            return Err(ImageError::Unsupported("HEVC inter slices"));
        }
        if pps.output_flag_present {
            r.skip(1);
        }
        if nal_type != 19 && nal_type != 20 {
            r.skip(sps.log2_max_poc_lsb as usize);
            let short_term_sps = r.flag();
            let n = sps.num_short_term_ref_pic_sets;
            if !short_term_sps {
                skip_st_ref_pic_set(&mut r, n, n, &sps.st_rps_num_delta_pocs)?;
            } else if n > 1 {
                let bits = 32 - (n - 1).leading_zeros();
                r.skip(bits as usize);
            }
            if sps.long_term_ref_pics_present {
                let mut num_lt_sps = 0;
                if sps.num_long_term_ref_pics_sps > 0 {
                    num_lt_sps = r.ue();
                    check(num_lt_sps <= sps.num_long_term_ref_pics_sps)?;
                }
                let num_lt_pics = r.ue();
                check(num_lt_pics <= 32)?;
                for i in 0..num_lt_sps + num_lt_pics {
                    if i < num_lt_sps {
                        if sps.num_long_term_ref_pics_sps > 1 {
                            let bits = 32 - (sps.num_long_term_ref_pics_sps - 1).leading_zeros();
                            r.skip(bits as usize);
                        }
                    } else {
                        r.skip(sps.log2_max_poc_lsb as usize + 1);
                    }
                    if r.flag() {
                        let _ = r.ue();
                    }
                }
            }
            if sps.temporal_mvp_enabled {
                r.skip(1);
            }
        }
        let mut sh = SliceHeader::default();
        if sps.sao_enabled {
            sh.sao_luma = r.flag();
            if sps.chroma_array_type != 0 {
                sh.sao_chroma = r.flag();
            }
        }
        let qp_delta = r.se();
        sh.qp_y = pps.init_qp.saturating_add(qp_delta);
        let qp_bd_offset = 6 * (sps.bit_depth_y as i32 - 8);
        check((-qp_bd_offset..=51).contains(&sh.qp_y))?;
        if pps.slice_chroma_qp_offsets_present {
            sh.cb_qp_offset = r.se();
            sh.cr_qp_offset = r.se();
            check((-12..=12).contains(&sh.cb_qp_offset) && (-12..=12).contains(&sh.cr_qp_offset))?;
        }
        if pps.chroma_qp_offset_list_enabled {
            sh.cu_chroma_qp_offset_enabled = r.flag();
        }
        let override_flag = pps.deblocking_override_enabled && r.flag();
        sh.deblocking_disabled = pps.deblocking_disabled;
        sh.beta_offset_div2 = pps.beta_offset_div2;
        sh.tc_offset_div2 = pps.tc_offset_div2;
        if override_flag {
            sh.deblocking_disabled = r.flag();
            if !sh.deblocking_disabled {
                sh.beta_offset_div2 = r.se();
                sh.tc_offset_div2 = r.se();
                check((-6..=6).contains(&sh.beta_offset_div2) && (-6..=6).contains(&sh.tc_offset_div2))?;
            }
        }
        sh.loop_filter_across_slices = pps.loop_filter_across_slices;
        if pps.loop_filter_across_slices && (sh.sao_luma || sh.sao_chroma || !sh.deblocking_disabled) {
            sh.loop_filter_across_slices = r.flag();
        }
        slice = Some(sh);
    }
    if pps.tiles_enabled || pps.entropy_coding_sync {
        let n = r.ue();
        check(n <= sps.pic_width_in_ctbs * sps.pic_height_in_ctbs)?;
        if n > 0 {
            let len = r.ue().saturating_add(1);
            check(len <= 32)?;
            // The entry points are not needed: every substream ends with a
            // terminating bin and byte alignment, so the next one starts
            // where the arithmetic decoder stopped.
            r.skip(n as usize * len as usize);
        }
    }
    if pps.slice_header_extension_present {
        let len = r.ue();
        check(len <= 256)?;
        r.skip(len as usize * 8);
    }
    // byte_alignment(): a one bit, then zeros.
    if r.bit() != 1 {
        return Err(BAD);
    }
    r.byte_align();
    if r.overrun {
        return Err(ImageError::Truncated);
    }
    Ok(SegmentHeader { first_in_pic, dependent, address, slice, data_offset: r.bit_pos() / 8 })
}
