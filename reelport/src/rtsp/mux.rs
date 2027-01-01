//! An MPEG transport stream made from what RTSP brings (ISO/IEC 13818-1): one program, its video on PID 0x100 and
//! its sound on 0x101, each access unit a PES packet with its time, the PAT and PMT before every keyframe. tslive.rs
//! cuts it into segments that hls.rs plays, as a live MPEG-TS channel's. Sound in the transport stream: AAC as ADTS
//! (stream type 0x0F); Opus as ETSI TS 102 366's Opus in MPEG-TS (stream type 0x06, a registration descriptor
//! "Opus", each packet after an opus_control_header); G.711 the same way under reelport's own registrations "ULAW"
//! and "ALAW" (the stream is never written out: it goes from here to the segment reader). A picture that lost data on
//! the way (slices left out by the depacketizer) carries reelport's mark DAMAGED as transport_private_data in the
//! adaptation field of its first packet (2.4.3.5), so the player conceals what is missing (mpeg.rs reads it).

pub const PMT_PID: u16 = 0x1000;
pub const VIDEO_PID: u16 = 0x100;
pub const SOUND_PID: u16 = 0x101;
/// The transport_private_data marking a picture that lost data on the way.
pub const DAMAGED: &[u8; 4] = b"RPdm";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Video {
    H264,
    Hevc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    Adts,
    Opus { channels: u8 },
    Ulaw,
    Alaw,
}

pub struct Mux {
    pub video: Option<Video>,
    pub sound: Option<Sound>,
    cc: [u8; 4],
    version: u8,
    /// The last decoding time written for the video (kept rising: RTP gives only presentation times).
    last_dts: Option<i64>,
    psi_done: bool,
}

/// The CRC-32 of a PSI section (ISO/IEC 13818-1 Annex A: polynomial 0x04C11DB7, no reflection).
fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in d {
        c ^= (b as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
        }
    }
    c
}

fn stamp(kind: u8, t: i64) -> [u8; 5] {
    let t = t & ((1 << 33) - 1);
    [
        (kind << 4) | (((t >> 30) as u8 & 7) << 1) | 1,
        (t >> 22) as u8,
        (((t >> 15) as u8) << 1) | 1,
        (t >> 7) as u8,
        ((t as u8) << 1) | 1,
    ]
}

/// The opus_control_header before an Opus (or here a G.711) packet of `len` octets: the 11-bit prefix 0x3FF, no
/// trims, no extension; au_size as 0xFF octets and a last one.
pub fn control_header(len: usize) -> Vec<u8> {
    let mut h = vec![0x7F, 0xE0];
    let mut n = len;
    while n >= 255 {
        h.push(0xFF);
        n -= 255;
    }
    h.push(n as u8);
    h
}

impl Mux {
    pub fn new(video: Option<Video>, sound: Option<Sound>) -> Mux {
        Mux { video, sound, cc: [0; 4], version: 0, last_dts: None, psi_done: false }
    }

    fn cc(&mut self, pid: u16) -> u8 {
        let i = match pid {
            0 => 0,
            PMT_PID => 1,
            VIDEO_PID => 2,
            _ => 3,
        };
        let c = self.cc[i];
        self.cc[i] = (c + 1) & 15;
        c
    }

    fn section(&mut self, out: &mut Vec<u8>, pid: u16, sec: &[u8]) {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | self.cc(pid);
        p[4] = 0; // pointer field
        p[5..5 + sec.len()].copy_from_slice(sec);
        out.extend_from_slice(&p);
    }

    /// The PAT and the PMT.
    pub fn psi(&mut self, out: &mut Vec<u8>) {
        let mut pat = vec![0x00, 0xB0, 0, 0x00, 0x01, 0xC1 | (self.version << 1), 0, 0, 0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
        let len = pat.len() - 3 + 4;
        pat[1] = 0xB0 | (len >> 8) as u8;
        pat[2] = len as u8;
        pat.extend_from_slice(&crc32(&pat).to_be_bytes());
        self.section(out, 0, &pat);
        let pcr = if self.video.is_some() { VIDEO_PID } else { SOUND_PID };
        let mut pmt = vec![0x02, 0xB0, 0, 0x00, 0x01, 0xC1 | (self.version << 1), 0, 0, 0xE0 | (pcr >> 8) as u8, pcr as u8, 0xF0, 0];
        if let Some(v) = self.video {
            pmt.extend_from_slice(&[if v == Video::H264 { 0x1B } else { 0x24 }, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0]);
        }
        if let Some(s) = self.sound {
            let (ty, desc): (u8, Vec<u8>) = match s {
                Sound::Adts => (0x0F, Vec::new()),
                Sound::Opus { channels } => (0x06, vec![0x05, 4, b'O', b'p', b'u', b's', 0x7F, 2, 0x80, channels]),
                Sound::Ulaw => (0x06, vec![0x05, 4, b'U', b'L', b'A', b'W']),
                Sound::Alaw => (0x06, vec![0x05, 4, b'A', b'L', b'A', b'W']),
            };
            pmt.extend_from_slice(&[ty, 0xE0 | (SOUND_PID >> 8) as u8, SOUND_PID as u8, 0xF0, desc.len() as u8]);
            pmt.extend_from_slice(&desc);
        }
        let len = pmt.len() - 3 + 4;
        pmt[1] = 0xB0 | (len >> 8) as u8;
        pmt[2] = len as u8;
        pmt.extend_from_slice(&crc32(&pmt).to_be_bytes());
        self.section(out, PMT_PID, &pmt);
        self.psi_done = true;
    }

    /// A picture (Annex B) at presentation time `pts` (90 kHz).
    pub fn picture(&mut self, out: &mut Vec<u8>, data: &[u8], pts: i64, key: bool) {
        self.picture_marked(out, data, pts, key, false);
    }

    /// A picture, marked DAMAGED when it lost data on the way.
    pub fn picture_marked(&mut self, out: &mut Vec<u8>, data: &[u8], pts: i64, key: bool, damaged: bool) {
        if key || !self.psi_done {
            self.psi(out);
        }
        // a decoding time that always rises and is never after the presentation time of a picture before it in
        // presentation order: the running highest presentation time (B-frames come after a later P)
        let dts = match self.last_dts {
            Some(d) if pts <= d => d + 1,
            _ => pts,
        };
        self.last_dts = Some(dts);
        self.pes(out, VIDEO_PID, 0xE0, data, pts, Some(dts), key, damaged);
    }

    /// A sound frame at `pts` (90 kHz): AAC with its ADTS header already on, Opus and G.711 as they came.
    pub fn sound(&mut self, out: &mut Vec<u8>, data: &[u8], pts: i64) {
        if !self.psi_done {
            self.psi(out);
        }
        let body: Vec<u8> = match self.sound {
            Some(Sound::Opus { .. } | Sound::Ulaw | Sound::Alaw) => {
                let mut b = control_header(data.len());
                b.extend_from_slice(data);
                b
            }
            _ => data.to_vec(),
        };
        let sid = if matches!(self.sound, Some(Sound::Adts)) { 0xC0 } else { 0xBD };
        self.pes(out, SOUND_PID, sid, &body, pts, None, false, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn pes(&mut self, out: &mut Vec<u8>, pid: u16, sid: u8, data: &[u8], pts: i64, dts: Option<i64>, key: bool, damaged: bool) {
        let mut h = vec![0, 0, 1, sid, 0, 0, 0x80, if dts.is_some() { 0xC0 } else { 0x80 }, if dts.is_some() { 10 } else { 5 }];
        h.extend_from_slice(&stamp(if dts.is_some() { 3 } else { 2 }, pts));
        if let Some(d) = dts {
            h.extend_from_slice(&stamp(1, d));
        }
        let len = h.len() - 6 + data.len();
        if len <= 0xFFFF {
            h[4] = (len >> 8) as u8;
            h[5] = len as u8;
        }
        let mut rest: Vec<u8> = h;
        rest.extend_from_slice(data);
        let mut at = 0;
        let mut first = true;
        while at < rest.len() {
            let mut p = [0xFFu8; 188];
            p[0] = 0x47;
            p[1] = (if first { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            let cc = self.cc(pid);
            // an adaptation field on the first packet of a keyframe (random access) or a video PES (its PCR), and
            // on the last to fill it up
            let mut af: Vec<u8> = Vec::new();
            if first && (key || pid == VIDEO_PID || (self.video.is_none() && pid == SOUND_PID)) {
                let mut flags = 0u8;
                if key {
                    flags |= 0x40;
                }
                let pcr_on = pid == VIDEO_PID || self.video.is_none();
                if pcr_on {
                    flags |= 0x10;
                }
                if damaged {
                    flags |= 0x02; // transport_private_data_flag
                }
                af.push(flags);
                if pcr_on {
                    let base = (dts.unwrap_or(pts) - 9000).max(0) & ((1 << 33) - 1);
                    af.extend_from_slice(&[(base >> 25) as u8, (base >> 17) as u8, (base >> 9) as u8, (base >> 1) as u8, (((base & 1) as u8) << 7) | 0x7E, 0]);
                }
                if damaged {
                    af.push(DAMAGED.len() as u8);
                    af.extend_from_slice(DAMAGED);
                }
            }
            let room = 184 - if af.is_empty() { 0 } else { af.len() + 1 };
            let left = rest.len() - at;
            if left < room {
                // stuffing: the adaptation field grows to fill the packet
                let need = 184 - left; // octets of adaptation field, its length octet included
                if af.is_empty() {
                    if need == 1 {
                        af = Vec::new();
                    } else {
                        af.push(0);
                    }
                }
                while af.len() + 1 < need {
                    af.push(0xFF);
                }
            }
            let has_af = !af.is_empty() || (left < room && 184 - left == 1);
            p[3] = (if has_af { 0x30 } else { 0x10 }) | cc;
            let mut i = 4;
            if has_af {
                p[4] = af.len() as u8;
                p[5..5 + af.len()].copy_from_slice(&af);
                i = 5 + af.len();
            }
            let n = (188 - i).min(left);
            p[i..i + n].copy_from_slice(&rest[at..at + n]);
            at += n;
            first = false;
            out.extend_from_slice(&p);
        }
    }
}
