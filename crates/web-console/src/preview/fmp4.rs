//! Pure-Rust zero-dependency ISO BMFF / fragmented MP4 (fMP4) muxer for low-latency browser
//! MediaSource Extensions (MSE) playback of hardware-encoded H.264 / H.265 Annex-B and Opus streams.
//!
//! Avoids FFmpeg transcoding or software re-encoding completely: each hardware-encoded Access Unit
//! is wrapped into a ~140-byte `moof` + `mdat` fragment in microseconds on single-core Cortex-A7.

use media_core::{AnnexBParser, H264NalType, H265NalType, VideoCodec};

pub const VIDEO_TIMESCALE: u32 = 90_000;
pub const AUDIO_TIMESCALE: u32 = 48_000;

/// Built fMP4 video initialization segment (`ftyp` + `moov`) and its exact MSE MIME codec string.
#[derive(Debug, Clone)]
pub struct VideoInitSegment {
    pub data: Vec<u8>,
    pub mime: String,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
}

/// Stateful per-stream fMP4 video muxer.
pub struct VideoFmp4Muxer {
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    init_segment: Option<VideoInitSegment>,
    seq_number: u32,
    decode_time_90k: u64,
}

impl VideoFmp4Muxer {
    pub fn new(codec: VideoCodec, width: u32, height: u32, fps: u32) -> Self {
        Self {
            codec,
            width: width.max(16),
            height: height.max(16),
            fps: fps.clamp(1, 120),
            vps: None,
            sps: None,
            pps: None,
            init_segment: None,
            seq_number: 1,
            decode_time_90k: 0,
        }
    }

    pub fn init_segment(&self) -> Option<&VideoInitSegment> {
        self.init_segment.as_ref()
    }

    /// Feed one Annex-B Access Unit. Returns `(newly_built_init_segment, media_segment_bytes)`.
    pub fn mux_access_unit(
        &mut self,
        annex_b: &[u8],
        is_keyframe: bool,
    ) -> (Option<VideoInitSegment>, Option<Vec<u8>>) {
        let nals = AnnexBParser::split_nals(annex_b);
        if nals.is_empty() {
            return (None, None);
        }

        let mut params_changed = false;
        let mut mdat_payload = Vec::with_capacity(annex_b.len() + 16);

        for nal in &nals {
            match self.codec {
                VideoCodec::H264 => match nal.h264_type() {
                    Some(H264NalType::Sps) => {
                        if self.sps.as_deref() != Some(nal.data.as_ref()) {
                            self.sps = Some(nal.data.to_vec());
                            params_changed = true;
                        }
                        continue;
                    }
                    Some(H264NalType::Pps) => {
                        if self.pps.as_deref() != Some(nal.data.as_ref()) {
                            self.pps = Some(nal.data.to_vec());
                            params_changed = true;
                        }
                        continue;
                    }
                    Some(H264NalType::Aud) => continue,
                    _ => {}
                },
                VideoCodec::H265 => match nal.h265_type() {
                    Some(H265NalType::Vps) => {
                        if self.vps.as_deref() != Some(nal.data.as_ref()) {
                            self.vps = Some(nal.data.to_vec());
                            params_changed = true;
                        }
                        continue;
                    }
                    Some(H265NalType::Sps) => {
                        if self.sps.as_deref() != Some(nal.data.as_ref()) {
                            self.sps = Some(nal.data.to_vec());
                            params_changed = true;
                        }
                        continue;
                    }
                    Some(H265NalType::Pps) => {
                        if self.pps.as_deref() != Some(nal.data.as_ref()) {
                            self.pps = Some(nal.data.to_vec());
                            params_changed = true;
                        }
                        continue;
                    }
                    Some(H265NalType::Aud) => continue,
                    _ => {}
                },
            }

            // Write 4-byte big-endian AVCC/HVCC length prefix + NAL body
            let len = nal.data.len() as u32;
            mdat_payload.extend_from_slice(&len.to_be_bytes());
            mdat_payload.extend_from_slice(&nal.data);
        }

        let mut new_init = None;
        if params_changed || self.init_segment.is_none() {
            if let Some(init) = self.try_build_init_segment() {
                self.init_segment = Some(init.clone());
                new_init = Some(init);
            }
        }

        if self.init_segment.is_none() || mdat_payload.is_empty() {
            return (new_init, None);
        }

        let sample_duration = (VIDEO_TIMESCALE / self.fps).max(1);
        let seg = build_media_segment(
            1,
            self.seq_number,
            self.decode_time_90k,
            sample_duration,
            is_keyframe,
            &mdat_payload,
        );
        self.seq_number = self.seq_number.wrapping_add(1).max(1);
        self.decode_time_90k = self.decode_time_90k.wrapping_add(sample_duration as u64);

        (new_init, Some(seg))
    }

    fn try_build_init_segment(&self) -> Option<VideoInitSegment> {
        match self.codec {
            VideoCodec::H264 => {
                let sps = self.sps.as_ref()?;
                let pps = self.pps.as_ref()?;
                if sps.len() < 4 {
                    return None;
                }
                let mime = format!(
                    "video/mp4; codecs=\"avc1.{:02x}{:02x}{:02x}\"",
                    sps[1], sps[2], sps[3]
                );
                let avcc = build_avcc_box(sps, pps);
                let entry = build_visual_sample_entry(b"avc1", self.width, self.height, &avcc);
                let data = build_init_segment(
                    1,
                    VIDEO_TIMESCALE,
                    b"vide",
                    "VideoHandler",
                    self.width,
                    self.height,
                    &entry,
                );
                Some(VideoInitSegment {
                    data,
                    mime,
                    codec: VideoCodec::H264,
                    width: self.width,
                    height: self.height,
                })
            }
            VideoCodec::H265 => {
                let vps = self.vps.as_ref()?;
                let sps = self.sps.as_ref()?;
                let pps = self.pps.as_ref()?;
                let (hvcc, mime) = build_hvcc_box(vps, sps, pps);
                let entry = build_visual_sample_entry(b"hvc1", self.width, self.height, &hvcc);
                let data = build_init_segment(
                    1,
                    VIDEO_TIMESCALE,
                    b"vide",
                    "VideoHandler",
                    self.width,
                    self.height,
                    &entry,
                );
                Some(VideoInitSegment {
                    data,
                    mime,
                    codec: VideoCodec::H265,
                    width: self.width,
                    height: self.height,
                })
            }
        }
    }
}

/// Build an fMP4 initialization segment for 48 kHz stereo Opus audio (`audio/mp4; codecs="opus"`).
pub fn build_opus_init_segment(sample_rate: u32, channels: u8) -> (Vec<u8>, String) {
    let ch = channels.max(1);
    let sr = if sample_rate == 0 {
        AUDIO_TIMESCALE
    } else {
        sample_rate
    };
    let mut dops_body = Vec::with_capacity(11);
    dops_body.push(0); // Version
    dops_body.push(ch); // OutputChannelCount
    dops_body.extend_from_slice(&312u16.to_be_bytes()); // PreSkip (6.5 ms @ 48kHz)
    dops_body.extend_from_slice(&sr.to_be_bytes()); // InputSampleRate
    dops_body.extend_from_slice(&0i16.to_be_bytes()); // OutputGain
    dops_body.push(0); // ChannelMappingFamily
    let dops = wrap_box(b"dOps", &dops_body);

    let mut entry_body = Vec::with_capacity(28 + dops.len());
    entry_body.extend_from_slice(&[0u8; 6]); // reserved
    entry_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry_body.extend_from_slice(&[0u8; 8]); // reserved
    entry_body.extend_from_slice(&(ch as u16).to_be_bytes()); // channelcount
    entry_body.extend_from_slice(&16u16.to_be_bytes()); // samplesize
    entry_body.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    entry_body.extend_from_slice(&(sr << 16).to_be_bytes()); // samplerate 16.16
    entry_body.extend_from_slice(&dops);
    let entry = wrap_box(b"Opus", &entry_body);

    let data = build_init_segment(2, AUDIO_TIMESCALE, b"soun", "SoundHandler", 0, 0, &entry);
    (data, "audio/mp4; codecs=\"opus\"".to_string())
}

/// Build an fMP4 media segment for one or more consecutive Opus frames.
pub fn build_opus_media_segment(
    seq_number: u32,
    base_decode_time_48k: u64,
    frames: &[&[u8]],
    samples_per_frame: u32,
) -> Vec<u8> {
    let mut mdat_payload = Vec::new();
    for f in frames {
        mdat_payload.extend_from_slice(f);
    }

    // mfhd
    let mut mfhd_body = Vec::with_capacity(8);
    mfhd_body.extend_from_slice(&0u32.to_be_bytes());
    mfhd_body.extend_from_slice(&seq_number.to_be_bytes());
    let mfhd = wrap_box(b"mfhd", &mfhd_body);

    // tfhd (flags = 0x020000 default-base-is-moof)
    let mut tfhd_body = Vec::with_capacity(8);
    tfhd_body.extend_from_slice(&0x0002_0000u32.to_be_bytes());
    tfhd_body.extend_from_slice(&2u32.to_be_bytes()); // track_id = 2
    let tfhd = wrap_box(b"tfhd", &tfhd_body);

    // tfdt (version 1)
    let mut tfdt_body = Vec::with_capacity(12);
    tfdt_body.extend_from_slice(&0x0100_0000u32.to_be_bytes());
    tfdt_body.extend_from_slice(&base_decode_time_48k.to_be_bytes());
    let tfdt = wrap_box(b"tfdt", &tfdt_body);

    // trun (flags = 0x000301: data-offset | sample-duration | sample-size)
    let mut trun_body = Vec::with_capacity(12 + frames.len() * 8);
    trun_body.extend_from_slice(&0x0000_0301u32.to_be_bytes());
    trun_body.extend_from_slice(&(frames.len() as u32).to_be_bytes());
    let data_offset_pos = trun_body.len();
    trun_body.extend_from_slice(&0i32.to_be_bytes()); // placeholder
    for f in frames {
        trun_body.extend_from_slice(&samples_per_frame.to_be_bytes());
        trun_body.extend_from_slice(&(f.len() as u32).to_be_bytes());
    }
    let trun_size = 8 + trun_body.len();
    let traf_size = 8 + tfhd.len() + tfdt.len() + trun_size;
    let moof_size = 8 + mfhd.len() + traf_size;
    let data_offset = (moof_size + 8) as i32;
    trun_body[data_offset_pos..data_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

    let trun = wrap_box(b"trun", &trun_body);
    let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = wrap_box(b"traf", &traf_body);

    let mut moof_body = Vec::with_capacity(mfhd.len() + traf.len());
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    let moof = wrap_box(b"moof", &moof_body);
    let mdat = wrap_box(b"mdat", &mdat_payload);

    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}

fn build_avcc_box(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(11 + sps.len() + pps.len());
    b.push(1); // configurationVersion
    b.push(sps[1]); // AVCProfileIndication
    b.push(sps[2]); // profile_compatibility
    b.push(sps[3]); // AVCLevelIndication
    b.push(0xFF); // 6 bits reserved (111111) + lengthSizeMinusOne (3 => 4 bytes)
    b.push(0xE1); // 3 bits reserved (111) + numOfSPS (1)
    b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    b.extend_from_slice(sps);
    b.push(1); // numOfPPS
    b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    b.extend_from_slice(pps);
    wrap_box(b"avcC", &b)
}

fn build_hvcc_box(vps: &[u8], sps: &[u8], pps: &[u8]) -> (Vec<u8>, String) {
    // Extract general_profile_tier_level from SPS RBSP if present (after 2B NAL hdr + 1B vps/max_sub_layers)
    let (profile_space_tier_idc, compat_flags, constraint_flags, level_idc) =
        extract_hevc_ptl_from_sps(sps);

    let profile_idc = profile_space_tier_idc & 0x1F;
    let tier_char = if (profile_space_tier_idc & 0x20) != 0 {
        'H'
    } else {
        'L'
    };
    let compat_rev = compat_flags.reverse_bits();
    let mime = format!(
        "video/mp4; codecs=\"hvc1.{}.{:#x}.{}{}.{:02x}\"",
        profile_idc, compat_rev, tier_char, level_idc, constraint_flags[0]
    )
    .replace("0x", "");

    let mut b = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
    b.push(1); // configurationVersion
    b.push(profile_space_tier_idc);
    b.extend_from_slice(&compat_flags.to_be_bytes());
    b.extend_from_slice(&constraint_flags);
    b.push(level_idc);
    b.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc
    b.push(0xFC); // parallelismType
    b.push(0xFD); // chromaFormat = 1 (4:2:0)
    b.push(0xF8); // bitDepthLumaMinus8 = 0
    b.push(0xF8); // bitDepthChromaMinus8 = 0
    b.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
    b.push(0x0F); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3 (4B)
    b.push(3); // numOfArrays (VPS, SPS, PPS)

    for (nal_type, data) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        b.push(0x80 | nal_type); // array_completeness=1 | nal_unit_type
        b.extend_from_slice(&1u16.to_be_bytes()); // numNalus = 1
        b.extend_from_slice(&(data.len() as u16).to_be_bytes());
        b.extend_from_slice(data);
    }

    (wrap_box(b"hvcC", &b), mime)
}

fn extract_hevc_ptl_from_sps(sps: &[u8]) -> (u8, u32, [u8; 6], u8) {
    // Strip emulation prevention bytes (0x00 0x00 0x03 -> 0x00 0x00) after 2-byte NAL header
    if sps.len() < 15 {
        return (1, 0x6000_0000, [0x90, 0, 0, 0, 0, 0], 120);
    }
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut i = 2usize;
    let mut zeros = 0usize;
    while i < sps.len() && rbsp.len() < 16 {
        let byte = sps[i];
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            i += 1;
            continue;
        }
        rbsp.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        i += 1;
    }
    // rbsp[0] = vps_id(4) | max_sub_layers_minus1(3) | temporal_id_nesting(1)
    // rbsp[1..13] = profile_tier_level (12 bytes)
    if rbsp.len() >= 13 {
        let p = rbsp[1];
        let compat = u32::from_be_bytes([rbsp[2], rbsp[3], rbsp[4], rbsp[5]]);
        let constraint = [rbsp[6], rbsp[7], rbsp[8], rbsp[9], rbsp[10], rbsp[11]];
        let level = rbsp[12];
        (p, compat, constraint, level)
    } else {
        (1, 0x6000_0000, [0x90, 0, 0, 0, 0, 0], 120)
    }
}

fn build_visual_sample_entry(
    fourcc: &[u8; 4],
    width: u32,
    height: u32,
    config_box: &[u8],
) -> Vec<u8> {
    let mut b = Vec::with_capacity(78 + config_box.len());
    b.extend_from_slice(&[0u8; 6]); // reserved
    b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    b.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    b.extend_from_slice(&(width as u16).to_be_bytes());
    b.extend_from_slice(&(height as u16).to_be_bytes());
    b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    b.extend_from_slice(&0u32.to_be_bytes()); // reserved
    b.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    b.extend_from_slice(&[0u8; 32]); // compressorname
    b.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    b.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
    b.extend_from_slice(config_box);
    wrap_box(fourcc, &b)
}

fn build_init_segment(
    track_id: u32,
    timescale: u32,
    handler_type: &[u8; 4],
    handler_name: &str,
    width: u32,
    height: u32,
    sample_entry: &[u8],
) -> Vec<u8> {
    let mut ftyp_body = Vec::with_capacity(20);
    ftyp_body.extend_from_slice(b"iso5");
    ftyp_body.extend_from_slice(&512u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"iso6");
    ftyp_body.extend_from_slice(b"mp41");
    let ftyp = wrap_box(b"ftyp", &ftyp_body);

    // mvhd (version 0)
    let mut mvhd_body = vec![0u8; 100];
    mvhd_body[12..16].copy_from_slice(&timescale.to_be_bytes());
    mvhd_body[20..24].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body[24..26].copy_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
                                                                 // unity matrix
    mvhd_body[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    mvhd_body[96..100].copy_from_slice(&(track_id + 1).to_be_bytes());
    let mvhd = wrap_box(b"mvhd", &mvhd_body);

    // tkhd (version 0, flags = 3)
    let mut tkhd_body = vec![0u8; 84];
    tkhd_body[3] = 0x03; // enabled | in_movie
    tkhd_body[12..16].copy_from_slice(&track_id.to_be_bytes());
    if handler_type == b"soun" {
        tkhd_body[36..38].copy_from_slice(&0x0100u16.to_be_bytes());
    }
    tkhd_body[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[56..60].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[72..76].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    tkhd_body[76..80].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd_body[80..84].copy_from_slice(&(height << 16).to_be_bytes());
    let tkhd = wrap_box(b"tkhd", &tkhd_body);

    // mdhd (version 0)
    let mut mdhd_body = vec![0u8; 24];
    mdhd_body[12..16].copy_from_slice(&timescale.to_be_bytes());
    mdhd_body[20..22].copy_from_slice(&0x55C4u16.to_be_bytes()); // und language
    let mdhd = wrap_box(b"mdhd", &mdhd_body);

    // hdlr
    let mut hdlr_body = Vec::with_capacity(24 + handler_name.len() + 1);
    hdlr_body.extend_from_slice(&[0u8; 8]); // version/flags + pre_defined
    hdlr_body.extend_from_slice(handler_type);
    hdlr_body.extend_from_slice(&[0u8; 12]); // reserved
    hdlr_body.extend_from_slice(handler_name.as_bytes());
    hdlr_body.push(0);
    let hdlr = wrap_box(b"hdlr", &hdlr_body);

    // vmhd or smhd
    let media_hdr = if handler_type == b"vide" {
        let mut vmhd = vec![0u8; 12];
        vmhd[3] = 1;
        wrap_box(b"vmhd", &vmhd)
    } else {
        wrap_box(b"smhd", &[0u8; 8])
    };

    // dinf -> dref -> url
    let url = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_body = Vec::with_capacity(8 + url.len());
    dref_body.extend_from_slice(&0u32.to_be_bytes());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let dref = wrap_box(b"dref", &dref_body);
    let dinf = wrap_box(b"dinf", &dref);

    // stsd
    let mut stsd_body = Vec::with_capacity(8 + sample_entry.len());
    stsd_body.extend_from_slice(&0u32.to_be_bytes());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(sample_entry);
    let stsd = wrap_box(b"stsd", &stsd_body);

    let stts = wrap_box(b"stts", &[0u8; 8]);
    let stsc = wrap_box(b"stsc", &[0u8; 8]);
    let stsz = wrap_box(b"stsz", &[0u8; 12]);
    let stco = wrap_box(b"stco", &[0u8; 8]);

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
    let stbl = wrap_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&media_hdr);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    let trak = wrap_box(b"trak", &trak_body);

    // mvex -> trex
    let mut trex_body = Vec::with_capacity(24);
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // version/flags
    trex_body.extend_from_slice(&track_id.to_be_bytes());
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    let trex = wrap_box(b"trex", &trex_body);
    let mvex = wrap_box(b"mvex", &trex);

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak);
    moov_body.extend_from_slice(&mvex);
    let moov = wrap_box(b"moov", &moov_body);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

fn build_media_segment(
    track_id: u32,
    seq_number: u32,
    base_decode_time: u64,
    sample_duration: u32,
    is_keyframe: bool,
    mdat_payload: &[u8],
) -> Vec<u8> {
    let mut mfhd_body = Vec::with_capacity(8);
    mfhd_body.extend_from_slice(&0u32.to_be_bytes());
    mfhd_body.extend_from_slice(&seq_number.to_be_bytes());
    let mfhd = wrap_box(b"mfhd", &mfhd_body);

    // tfhd: flags = 0x020000 (default-base-is-moof)
    let mut tfhd_body = Vec::with_capacity(8);
    tfhd_body.extend_from_slice(&0x0002_0000u32.to_be_bytes());
    tfhd_body.extend_from_slice(&track_id.to_be_bytes());
    let tfhd = wrap_box(b"tfhd", &tfhd_body);

    // tfdt: version 1 (64-bit baseMediaDecodeTime)
    let mut tfdt_body = Vec::with_capacity(12);
    tfdt_body.extend_from_slice(&0x0100_0000u32.to_be_bytes());
    tfdt_body.extend_from_slice(&base_decode_time.to_be_bytes());
    let tfdt = wrap_box(b"tfdt", &tfdt_body);

    // trun: flags = 0x000701 (data-offset | sample-duration | sample-size | sample-flags)
    let sample_flags: u32 = if is_keyframe {
        0x0200_0000 // sample_depends_on = 2 (does not depend on others / sync)
    } else {
        0x0101_0000 // sample_depends_on = 1 (depends on others) | sample_is_non_sync_sample = 1
    };
    let mut trun_body = Vec::with_capacity(24);
    trun_body.extend_from_slice(&0x0000_0701u32.to_be_bytes());
    trun_body.extend_from_slice(&1u32.to_be_bytes()); // sample_count = 1
    let offset_pos = trun_body.len();
    trun_body.extend_from_slice(&0i32.to_be_bytes()); // placeholder
    trun_body.extend_from_slice(&sample_duration.to_be_bytes());
    trun_body.extend_from_slice(&(mdat_payload.len() as u32).to_be_bytes());
    trun_body.extend_from_slice(&sample_flags.to_be_bytes());

    let trun_size = 8 + trun_body.len();
    let traf_size = 8 + tfhd.len() + tfdt.len() + trun_size;
    let moof_size = 8 + mfhd.len() + traf_size;
    let data_offset = (moof_size + 8) as i32;
    trun_body[offset_pos..offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

    let trun = wrap_box(b"trun", &trun_body);
    let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = wrap_box(b"traf", &traf_body);

    let mut moof_body = Vec::with_capacity(mfhd.len() + traf.len());
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    let moof = wrap_box(b"moof", &moof_body);
    let mdat = wrap_box(b"mdat", mdat_payload);

    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}

fn wrap_box(fourcc: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total = (8 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_fmp4_muxer_produces_valid_init_and_media_segments() {
        let mut mux = VideoFmp4Muxer::new(VideoCodec::H264, 1920, 1080, 60);
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9]); // SPS (High@4.0)
        idr.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]); // PPS
        idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xA0]); // IDR

        let (init, seg) = mux.mux_access_unit(&idr, true);
        let init = init.expect("should emit init segment");
        assert_eq!(init.mime, "video/mp4; codecs=\"avc1.640028\"");
        assert_eq!(&init.data[4..8], b"ftyp");
        assert!(init.data.windows(4).any(|w| w == b"avcC"));

        let seg = seg.expect("should emit media segment");
        assert_eq!(&seg[4..8], b"moof");
        assert!(seg.windows(4).any(|w| w == b"mdat"));
    }

    #[test]
    fn h265_fmp4_muxer_produces_hvcc_init_and_media_segments() {
        let mut mux = VideoFmp4Muxer::new(VideoCodec::H265, 1920, 1080, 60);
        let mut idr = Vec::new();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]); // VPS
        idr.extend_from_slice(&[
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
            0x03, 0x00, 0x00, 0x03, 0x00, 0x78,
        ]); // SPS (Main@4.0)
        idr.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72]); // PPS
        idr.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01]); // IDR_W_RADL

        let (init, seg) = mux.mux_access_unit(&idr, true);
        let init = init.expect("should emit HEVC init segment");
        assert!(init.mime.starts_with("video/mp4; codecs=\"hvc1."));
        assert!(init.data.windows(4).any(|w| w == b"hvcC"));
        assert!(seg.is_some());
    }

    #[test]
    fn opus_init_and_media_segment_boxes_are_valid() {
        let (init, mime) = build_opus_init_segment(48_000, 2);
        assert_eq!(mime, "audio/mp4; codecs=\"opus\"");
        assert!(init.windows(4).any(|w| w == b"dOps"));
        let seg = build_opus_media_segment(1, 0, &[&[0xFC, 0xFF, 0xFE]], 240);
        assert_eq!(&seg[4..8], b"moof");
        assert!(seg.windows(4).any(|w| w == b"mdat"));
    }
}
