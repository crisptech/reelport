//! MPEG-2 systems streams (ITU-T H.222.0 | ISO/IEC 13818-1): transport streams (2.4: 188-octet packets; the
//! 192-octet packets of M2TS, whose 4 leading octets are taken as opaque; 204-octet packets with parity after the
//! 188) and program streams (2.5: packs, the system header, the program stream map, PES packets).
//!
//! Transport streams: the program association table and each program's map (sections checked by their CRC_32,
//! Annex A), the streams of every program by their stream_type (Table 2-34) and descriptors; PES packets put back
//! together per PID (2.4.3.6), the continuity_counter checked (2.4.3.3: a duplicate packet dropped, a gap marks the
//! PES packet in progress damaged, the discontinuity_indicator lets the counter jump). Program streams: the
//! stream_id (Table 2-22) names the stream; private_stream_1 sub-streams by their first payload octet (the DVD-Video
//! convention, not part of H.222.0: AC-3 0x80-0x87, DTS 0x88-0x8F and LPCM 0xA0-0xA7, after a sub-stream header of
//! 4 octets, 7 for LPCM); a program stream map, when there is one, gives the stream types. An ISO/IEC 11172-1
//! (MPEG-1) system stream is read the same way, with that standard's own pack and packet headers.
//!
//! Time stamps (PTS/DTS, 33 bits of a 90 kHz clock) are unwrapped against the nearest earlier one (or, after a
//! jump into the file, against the time the file's position suggests), so a file crossing 2^33 (26.5 hours) or
//! longer than that keeps counting. The start is the program's smallest first PTS and the duration runs to its
//! largest last one; both come from reading the start and the end of the file (`HEAD_SCAN`, `TAIL_SCAN`). There
//! is no index: a seek bisects the file by the time stamps of the stream sought in, then reads forward from a
//! little before to the last keyframe (video) or frame (sound) at or before the time.
//!
//! Video access units (H.264, HEVC, MPEG-2) are cut from the elementary stream where the codec's rules start a new
//! one (H.264 7.4.1.2.3, H.265 7.4.2.4.4; MPEG-2: a sequence header, group of pictures header or picture start code
//! after a picture's slices, the second field of a field pair staying with the first, H.262 6.1.1) and get the PTS of the PES packet in which they start (2.4.3.7: a PTS
//! refers to the first access unit commencing in the packet); sound frames likewise, cut by their sync words.
//! Damaged data (a continuity gap, a packet flagged with transport_error_indicator, a PES packet that does not
//! parse) is skipped: a damaged sound frame is left out (the time stamps place the next one), a damaged picture
//! makes the video wait for the next keyframe. Portable: no Windows types. Every length read from the file is
//! bounds-checked, and no count read from it sizes an allocation: a hostile file gives an error or less data,
//! never a panic.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// The 90 kHz clock of PTS and DTS.
pub const TICKS: i64 = 90_000;
/// PTS and DTS are 33 bits.
pub const WRAP: i64 = 1 << 33;
/// Octets searched for the first packet (junk before it is skipped).
const SYNC_SEARCH: u64 = 1 << 20;
/// Octets read from the start to find the streams, their first time stamps and their formats.
pub const HEAD_SCAN: u64 = 8 << 20;
/// Octets read from the end for the last time stamps.
pub const TAIL_SCAN: u64 = 4 << 20;
/// Files up to this size are read whole when opened for the media info (every damaged packet counted).
pub const FULL_SCAN: u64 = 64 << 20;
/// A PES packet longer than this is cut there (damage: video PES packets of unbounded length end at the next one).
const MAX_PES: usize = 16 << 20;
/// An access unit longer than this is damage.
const MAX_AU: usize = 32 << 20;
const MAX_PROGRAMS: usize = 64;
const MAX_STREAMS: usize = 128;
/// Payload kept per stream at open for telling the codec from the data.
const SNIFF: usize = 16 << 10;
/// Time stamps kept per video stream at open for the picture period.
const PERIOD_SAMPLES: usize = 64;
/// Bisection stops when the span is this small; the seek then reads forward.
const BISECT_SPAN: u64 = 256 << 10;
/// Octets read forward from a position for its first time stamp.
const PROBE_SPAN: u64 = 4 << 20;
/// A time stamp step larger than this (either way) is a time-base discontinuity, not a wrap or reordering.
const JUMP: i64 = 30 * TICKS;
/// The read window.
const WINDOW: usize = 256 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// Transport stream: packets of `size` octets (188; 192 for M2TS; 204 with parity), the sync byte `lead` in.
    Ts { size: u32, lead: u32 },
    /// Program stream.
    Ps,
    /// MPEG-1's (a system stream).
    OldPs,
}

/// What an elementary stream holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Es {
    H264,
    Hevc,
    /// ISO/IEC 11172-2 or H.262 video.
    Mpeg2Video,
    /// ISO/IEC 14496-2 video.
    Mpeg4Video,
    Vc1,
    /// AAC in ADTS (ISO/IEC 13818-7, stream type 0x0F).
    Adts,
    /// AAC in LATM (ISO/IEC 14496-3, stream type 0x11).
    Latm,
    /// MPEG-1/2 audio, layer from the frames (`layer`): 3 decodes.
    Mpa,
    Ac3,
    Eac3,
    Dts,
    /// PS private stream 1, sub-streams 0xA0-0xA7.
    DvdLpcm,
    /// TS stream type 0x80 (Blu-ray).
    BdLpcm,
    TrueHd,
    /// Opus (ETSI TS 102 366's Opus in MPEG-TS: stream type 0x06, registration "Opus", each packet after an
    /// opus_control_header).
    Opus,
    /// G.711 mu-law and A-law, 8 kHz mono, as rtsp.rs writes them for itself (registrations "ULAW" and "ALAW", each
    /// packet after an opus_control_header): never in a file.
    Ulaw,
    Alaw,
    /// DVB subtitles (ETSI EN 300 743): TS stream type 0x06 with a subtitling descriptor (0x59).
    DvbSub,
    /// Blu-ray presentation graphics: TS stream type 0x90.
    Pgs,
    /// DVD sub-pictures: PS private stream 1, sub-streams 0x20-0x3F.
    DvdSub,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
    Other,
}

impl Es {
    pub fn kind(&self) -> Kind {
        match self {
            Es::H264 | Es::Hevc | Es::Mpeg2Video | Es::Mpeg4Video | Es::Vc1 => Kind::Video,
            Es::Adts | Es::Latm | Es::Mpa | Es::Ac3 | Es::Eac3 | Es::Dts | Es::DvdLpcm | Es::BdLpcm | Es::TrueHd | Es::Opus | Es::Ulaw | Es::Alaw => Kind::Audio,
            Es::DvbSub | Es::Pgs | Es::DvdSub => Kind::Subtitle,
            Es::Other => Kind::Other,
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Es::H264 => "H.264",
            Es::Hevc => "HEVC",
            Es::Mpeg2Video => "MPEG-2 video",
            Es::Mpeg4Video => "MPEG-4 Part 2",
            Es::Vc1 => "VC-1",
            Es::Adts => "AAC",
            Es::Latm => "AAC (LATM)",
            Es::Mpa => "MPEG audio",
            Es::Ac3 => "AC-3",
            Es::Eac3 => "E-AC-3",
            Es::Dts => "DTS",
            Es::DvdLpcm => "LPCM",
            Es::BdLpcm => "LPCM (Blu-ray)",
            Es::TrueHd => "Dolby TrueHD",
            Es::Opus => "Opus",
            Es::Ulaw => "G.711 mu-law",
            Es::Alaw => "G.711 A-law",
            // subtitles by the names ffprobe gives them, as the probe lists every subtitle track
            Es::DvbSub => "dvb_subtitle",
            Es::Pgs => "hdmv_pgs_subtitle",
            Es::DvdSub => "dvd_subtitle",
            Es::Other => "data",
        }
    }
}

/// The DVD LPCM sub-stream header's format (octets 5 and 6 of the sub-stream header as FFmpeg writes them, a
/// black box: quantization in the top 2 bits (16, 20, 24 bits), the rate in the next 2 (48, 96 kHz), the channels
/// less one in the low 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lpcm {
    pub bits: u32,
    pub rate: u32,
    pub channels: u32,
}

impl Lpcm {
    pub fn parse(b: u8) -> Option<Lpcm> {
        let bits = [16, 20, 24, 0][(b >> 6) as usize];
        let rate = [48000, 96000, 44100, 32000][((b >> 4) & 3) as usize];
        (bits > 0).then_some(Lpcm { bits, rate, channels: (b & 7) as u32 + 1 })
    }
    /// Octets of one group, a whole number of samples: 24 bits come in units of four sample values (in channel
    /// order, running on across samples), so a group is the fewest whole samples that fill whole units.
    pub fn group(&self) -> usize {
        let ch = self.channels as usize;
        match self.bits {
            16 => 2 * ch,
            20 => 5 * ch,
            _ => 3 * self.unit_values(),
        }
    }
    pub fn group_samples(&self) -> usize {
        match self.bits {
            16 => 1,
            20 => 2,
            _ => self.unit_values() / self.channels as usize,
        }
    }
    /// Sample values in a 24-bit group: the least common multiple of 4 and the channel count.
    fn unit_values(&self) -> usize {
        let ch = self.channels as usize;
        [4, 4, 12, 4, 20, 12, 28, 8][ch - 1]
    }
}

/// A Blu-ray LPCM frame's 4-octet header (stream type 0x80; each PES packet holds one frame), as public patent texts
/// describe it (US 7,746,751 B2 and WO 2015/050001 A1): audio_data_payload_size (16 bits, the octets after the
/// header), channel_assignment (4), sampling_frequency (4: 1 48 kHz, 4 96 kHz, 5 192 kHz), bits_per_sample (2: 1 16
/// bits, 2 20 bits, 3 24 bits), start_flag (1), 5 reserved. Then the samples, big-endian, channel by channel in
/// groups of one sample each (20 bits in 24 with the low 4 bits zero); an odd channel count gets a channel of
/// zeros after the last, so a group always holds an even number of channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BdLpcm {
    pub payload: usize,
    pub assignment: u8,
    pub rate: u32,
    pub bits: u32,
}

impl BdLpcm {
    /// The header at the start of `d`; None when it is not a valid one (reserved values, a payload that is not
    /// whole groups).
    pub fn parse(d: &[u8]) -> Option<BdLpcm> {
        let h = d.get(..4)?;
        let rate = match h[2] & 15 {
            1 => 48_000,
            4 => 96_000,
            5 => 192_000,
            _ => return None,
        };
        let l = BdLpcm { payload: u16::from_be_bytes([h[0], h[1]]) as usize, assignment: h[2] >> 4, rate, bits: [0, 16, 20, 24][(h[3] >> 6) as usize] };
        (l.bits > 0 && l.layout().is_some() && l.payload > 0 && l.payload.is_multiple_of(l.group())).then_some(l)
    }

    /// The channel assignment: the channels coded (with the padding), the coded channel each output channel comes
    /// from in WAVE order, and the WAVE channel mask. The coded order is the one Blu-ray LPCM muxers write (front
    /// left, front right, centre, then the surrounds: left, the two back ones, right; the low-frequency channel
    /// last): the patents name the channels of each assignment (L C R ...) but not their order in a group.
    fn layout(&self) -> Option<(usize, &'static [usize], u32)> {
        Some(match self.assignment {
            1 => (2, &[0], 0x4),                         // mono
            3 => (2, &[0, 1], 0x3),                      // L R
            4 => (4, &[0, 1, 2], 0x7),                   // L R C (3/0)
            5 => (4, &[0, 1, 2], 0x103),                 // L R S (2/1)
            6 => (4, &[0, 1, 2, 3], 0x107),              // L R C S (3/1)
            7 => (4, &[0, 1, 2, 3], 0x603),              // L R LS RS (2/2)
            8 => (6, &[0, 1, 2, 3, 4], 0x607),           // L R C LS RS (3/2)
            9 => (6, &[0, 1, 2, 5, 3, 4], 0x60F),        // L R C LS RS LFE (3/2+LFE)
            10 => (8, &[0, 1, 2, 4, 5, 3, 6], 0x637),    // L R C LS Lb Rb RS (3/4)
            11 => (8, &[0, 1, 2, 7, 4, 5, 3, 6], 0x63F), // L R C LS Lb Rb RS LFE (3/4+LFE)
            _ => return None,
        })
    }

    /// Channels played (the padding left out).
    pub fn channels(&self) -> u32 {
        self.layout().map_or(0, |l| l.1.len() as u32)
    }

    pub fn mask(&self) -> u32 {
        self.layout().map_or(0, |l| l.2)
    }

    /// Octets of a sample value (20 bits are carried in 3).
    pub fn sample_octets(&self) -> usize {
        if self.bits == 16 {
            2
        } else {
            3
        }
    }

    /// Octets of one group (one sample of every coded channel).
    pub fn group(&self) -> usize {
        self.layout().map_or(1, |l| l.0) * self.sample_octets()
    }

    /// Samples per channel in the frame.
    pub fn samples(&self) -> u32 {
        (self.payload / self.group()) as u32
    }

    /// The samples of a frame's payload `d` (after the header; whole groups only) as plain big-endian samples of
    /// `sample_octets` each, interleaved in WAVE order, the padding channel left out. `fault` is a test-only control
    /// that must fail an accuracy check: 3 the channels in reverse order, 5 each sample's octets reversed (9: a
    /// planted panic, the mutation loop's control).
    pub fn plain(&self, d: &[u8], fault: u8, out: &mut Vec<u8>) {
        assert!(fault != 9, "planted panic: the mutation loop's control");
        let Some((coded, order, _)) = self.layout() else { return };
        let w = self.sample_octets();
        let g = coded * w;
        let n = d.len().min(self.payload) / g;
        out.reserve(n * order.len() * w);
        for group in d[..n * g].chunks_exact(g) {
            for k in 0..order.len() {
                let c = if fault == 3 { order[order.len() - 1 - k] } else { order[k] };
                let s = &group[c * w..(c + 1) * w];
                if fault == 5 {
                    out.extend(s.iter().rev());
                } else {
                    out.extend_from_slice(s);
                    if self.bits == 20 {
                        // the 4 bits below a 20-bit sample are not part of it
                        let last = out.len() - 1;
                        out[last] &= 0xF0;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub program: u16,
    /// TS: the PID; PS: the stream_id.
    pub pid: u16,
    /// PS private stream 1: the sub-stream number.
    pub sub: Option<u8>,
    /// The stream_type of the program map (PS without a map: 0).
    pub stream_type: u8,
    pub es: Es,
    /// MPEG audio: the layer of the first frame (0 unknown).
    pub layer: u8,
    /// ISO 639 language (descriptor 0x0A), empty when not given.
    pub language: String,
    /// The registration descriptor's format_identifier.
    pub registration: Option<[u8; 4]>,
    /// First and last PTS seen (unwrapped).
    pub first: Option<i64>,
    pub last: Option<i64>,
    /// PES packets seen while scanning.
    pub pes: u64,
    /// Ticks between pictures (video), 0 when unknown.
    pub period: i64,
    pub lpcm: Option<Lpcm>,
    sniff: Vec<u8>,
    times: Vec<i64>,
}

impl Stream {
    fn new(program: u16, pid: u16, sub: Option<u8>, stream_type: u8) -> Stream {
        Stream { program, pid, sub, stream_type, es: Es::Other, layer: 0, language: String::new(), registration: None, first: None, last: None, pes: 0, period: 0, lpcm: None, sniff: Vec::new(), times: Vec::new() }
    }

    /// The number the media info and track choice use: TS the PID; PS the stream_id, times 256 plus the
    /// sub-stream number for private stream 1.
    pub fn number(&self) -> u64 {
        match self.sub {
            Some(s) => ((self.pid as u64) << 8) | s as u64,
            None => self.pid as u64,
        }
    }

    /// The key PES packets carry (`Pes::key`).
    pub fn key(&self) -> u32 {
        ((self.pid as u32) << 8) | self.sub.map_or(0, |s| s as u32 | 0x1_0000)
    }

    /// Why reelport does not play the stream; None when it does (sound: as far as the container goes).
    pub fn refusal(&self) -> Option<String> {
        Some(match self.es {
            // MPEG-2 video: what the stream itself refuses (4:4:4) is found when it is opened (mpeg2::refusal)
            Es::H264 | Es::Hevc | Es::Mpeg2Video | Es::Adts | Es::Ac3 | Es::Eac3 | Es::Dts | Es::Opus | Es::Ulaw | Es::Alaw | Es::BdLpcm => return None,
            Es::DvdLpcm => match self.lpcm {
                Some(l) if l.bits == 20 => "20-bit LPCM is not supported yet (16 and 24 bits are)".into(),
                _ => return None,
            },
            // every layer (I and II by Windows' MPEG audio decoder; without it the open says why)
            Es::Mpa => return None,
            Es::Mpeg4Video => "MPEG-4 Part 2 video is recognised but not decoded yet: its software decoder comes with milestone M12".into(),
            Es::Vc1 => "VC-1 video is not one reelport decodes".into(),
            Es::Latm => "AAC in LATM (stream type 0x11) is recognised but not read: LATM is defined in ISO/IEC 14496-3, which reelport is not written from".into(),
            Es::TrueHd => "Dolby TrueHD is not one reelport decodes".into(),
            Es::DvbSub | Es::Pgs | Es::DvdSub => return None,
            Es::Other => format!("stream type 0x{:02x} is not one reelport plays", self.stream_type),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Program {
    pub number: u16,
    pub pmt_pid: u16,
    pub pcr_pid: u16,
    /// The program's start (its streams' smallest first PTS) and end (largest last PTS), unwrapped; 0 when none.
    pub t0: i64,
    pub end: i64,
    pmt_seen: bool,
}

/// Damage met while reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Damage {
    /// Times the packet or pack sync was lost and found again, and the octets skipped doing so.
    pub resyncs: u64,
    pub skipped: u64,
    /// Continuity counter gaps (2.4.3.3) not announced by the discontinuity_indicator.
    pub cc_errors: u64,
    /// Packets with transport_error_indicator set.
    pub tei: u64,
    /// discontinuity_indicator set where the counter jumped.
    pub discontinuities: u64,
    /// PES packets that did not parse, or that were cut short.
    pub bad_pes: u64,
    /// Sections whose CRC_32 failed.
    pub bad_sections: u64,
    /// Octets of a last packet the file ends inside (cut short).
    pub cut: u64,
}

impl Damage {
    pub fn any(&self) -> bool {
        self.resyncs + self.cc_errors + self.tei + self.bad_pes + self.bad_sections + self.cut > 0
    }
    pub fn add(&mut self, o: &Damage) {
        self.resyncs += o.resyncs;
        self.skipped += o.skipped;
        self.cc_errors += o.cc_errors;
        self.tei += o.tei;
        self.discontinuities += o.discontinuities;
        self.bad_pes += o.bad_pes;
        self.bad_sections += o.bad_sections;
        self.cut += o.cut;
    }
    /// In words, for the media info's note (empty when there was none).
    pub fn describe(&self) -> String {
        let mut v = Vec::new();
        let n = |k: u64, one: &str, many: &str| if k == 1 { format!("1 {one}") } else { format!("{k} {many}") };
        if self.cc_errors > 0 {
            v.push(n(self.cc_errors, "continuity counter gap (packets lost)", "continuity counter gaps (packets lost)"));
        }
        if self.tei > 0 {
            v.push(n(self.tei, "packet flagged with a transport error", "packets flagged with a transport error"));
        }
        if self.resyncs > 0 {
            v.push(format!("{} ({} octets skipped)", n(self.resyncs, "loss of sync", "losses of sync"), self.skipped));
        }
        if self.bad_pes > 0 {
            v.push(n(self.bad_pes, "PES packet damaged or cut short", "PES packets damaged or cut short"));
        }
        if self.bad_sections > 0 {
            v.push(n(self.bad_sections, "table section with a bad CRC", "table sections with a bad CRC"));
        }
        if self.cut > 0 {
            v.push(format!("the file ends {} into a packet (cut short)", n(self.cut, "octet", "octets")));
        }
        v.join(", ")
    }
}

#[derive(Clone, Debug)]
pub struct Mpeg {
    pub form: Form,
    /// The file offset of the first packet (or pack): junk before it is skipped.
    pub first: u64,
    pub len: u64,
    pub programs: Vec<Program>,
    pub streams: Vec<Stream>,
    /// Damage seen while scanning at open.
    pub damage: Damage,
    /// Time-base jumps seen while scanning.
    pub jumps: u64,
    /// Octets per tick, from the scan (for placing a position in time); 0 when unknown.
    pub rate: f64,
    /// The whole file was read at open (else the first `HEAD_SCAN` and last `TAIL_SCAN` octets).
    pub whole: bool,
    /// The time stamps crossed 2^33.
    pub wrapped: bool,
    pub program_map: bool,
}

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("can't read the file: {e}"))
}

/// Reads up to `buf.len()` octets at `pos`; the number read (short at the end of the file).
fn read_at<R: Read + Seek>(r: &mut R, pos: u64, buf: &mut [u8]) -> Result<usize> {
    io(r.seek(SeekFrom::Start(pos)))?;
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    Ok(n)
}

/// A window on the file, refilled as reading moves on.
struct Win {
    buf: Vec<u8>,
    at: u64,
}

impl Win {
    fn new() -> Win {
        Win { buf: Vec::new(), at: 0 }
    }
    /// `n` octets at `pos` (fewer at the end of the file), the window moved there when they are not in it.
    fn get<R: Read + Seek>(&mut self, r: &mut R, pos: u64, n: usize) -> Result<&[u8]> {
        let inside = pos >= self.at && pos + n as u64 <= self.at + self.buf.len() as u64;
        if !inside {
            let want = n.max(WINDOW);
            self.buf.resize(want, 0);
            let got = read_at(r, pos, &mut self.buf)?;
            self.buf.truncate(got);
            self.at = pos;
        }
        let s = (pos - self.at) as usize;
        let e = (s + n).min(self.buf.len());
        Ok(&self.buf[s.min(e)..e])
    }
}

/// The time stamp `raw` (33 bits) placed nearest to `near`.
pub fn unwrap(raw: i64, near: i64) -> i64 {
    let k = (near - raw + WRAP / 2).div_euclid(WRAP);
    raw + k * WRAP
}

/// A 33-bit time stamp coded in 5 octets with marker bits (Table 2-21).
fn stamp(d: &[u8]) -> Option<i64> {
    if d.len() < 5 || d[0] & 1 == 0 || d[2] & 1 == 0 || d[4] & 1 == 0 {
        return None;
    }
    Some((((d[0] >> 1) & 7) as i64) << 30 | (d[1] as i64) << 22 | ((d[2] >> 1) as i64) << 15 | (d[3] as i64) << 7 | (d[4] >> 1) as i64)
}

/// A PES packet header at the start of `d` (from the packet_start_code_prefix): the stream_id, the
/// PES_packet_length (None when 0, unbounded), where the payload starts, PTS, DTS. None when it does not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PesHead {
    sid: u8,
    len: Option<usize>,
    payload: usize,
    pts: Option<i64>,
    dts: Option<i64>,
}

/// Stream ids whose PES packets have no optional header (Table 2-21).
fn bare(sid: u8) -> bool {
    matches!(sid, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF)
}

fn pes_head(d: &[u8]) -> Option<PesHead> {
    if d.len() < 6 || d[0] != 0 || d[1] != 0 || d[2] != 1 {
        return None;
    }
    let sid = d[3];
    let n = u16::from_be_bytes([d[4], d[5]]) as usize;
    let len = (n > 0).then_some(n);
    if bare(sid) {
        return Some(PesHead { sid, len, payload: 6, pts: None, dts: None });
    }
    if d.len() < 9 || d[6] >> 6 != 2 {
        return None;
    }
    let flags = d[7] >> 6;
    let hl = d[8] as usize;
    let payload = 9 + hl;
    if len.is_some_and(|n| payload > 6 + n) || d.len() < payload {
        return None;
    }
    let (mut pts, mut dts) = (None, None);
    match flags {
        2 if hl >= 5 && d[9] >> 4 == 2 => pts = stamp(&d[9..14]),
        3 if hl >= 10 && d[9] >> 4 == 3 && d[14] >> 4 == 1 => {
            pts = stamp(&d[9..14]);
            dts = stamp(&d[14..19]);
        }
        0 => {}
        // '01' is forbidden; a flag without its field is damage
        _ => return None,
    }
    if flags >= 2 && pts.is_none() {
        return None;
    }
    Some(PesHead { sid, len, payload, pts, dts })
}

/// A packet header of an MPEG-1 system stream (ISO/IEC 11172-1): stuffing, the buffer's size, then the time stamps.
fn old_packet_head(d: &[u8]) -> Option<PesHead> {
    if d.len() < 7 || d[..3] != [0, 0, 1] {
        return None;
    }
    let sid = d[3];
    let n = u16::from_be_bytes([d[4], d[5]]) as usize;
    let mut at = 6;
    let (mut pts, mut dts) = (None, None);
    if sid != 0xBF {
        while at < 6 + 16 && d.get(at) == Some(&0xFF) {
            at += 1;
        }
        if d.get(at)? >> 6 == 1 {
            at += 2;
        }
        match d.get(at)? >> 4 {
            2 => {
                pts = Some(stamp(d.get(at..at + 5)?)?);
                at += 5;
            }
            3 => {
                pts = Some(stamp(d.get(at..at + 5)?)?);
                dts = Some(stamp(d.get(at + 5..at + 10)?)?);
                at += 10;
            }
            _ if d[at] == 0x0F => at += 1,
            _ => return None,
        }
    }
    (at <= 6 + n).then_some(PesHead { sid, len: Some(n), payload: at, pts, dts })
}

impl Form {
    /// A program stream, of MPEG-2 or MPEG-1: packs of packets.
    fn packs(self) -> bool {
        matches!(self, Form::Ps | Form::OldPs)
    }
    fn packet_head(self, d: &[u8]) -> Option<PesHead> {
        if self == Form::OldPs {
            old_packet_head(d)
        } else {
            pes_head(d)
        }
    }
}

/// CRC_32 of Annex A over a whole section (its CRC_32 included): 0 when it is right.
pub fn crc32(d: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = (i as u32) << 24;
            for _ in 0..8 {
                c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            }
            *e = c;
        }
        t
    });
    d.iter().fold(0xFFFF_FFFFu32, |c, &b| (c << 8) ^ t[((c >> 24) as u8 ^ b) as usize])
}

/// The packet size and the sync byte's place for a transport stream whose packets start at `at` in `d`, by
/// the sync byte recurring (at least `need` times, or from the first packet to the end of a `d` shorter than that: two
/// that happen to stand near the end say nothing).
fn ts_form_at(d: &[u8], at: usize, need: usize) -> Option<Form> {
    for (size, lead) in [(188usize, 0usize), (192, 4), (204, 0)] {
        let mut k = 0;
        while at + lead + k * size < d.len() && d[at + lead + k * size] == 0x47 {
            k += 1;
        }
        let to_end = at + lead + k * size >= d.len();
        if k >= need || (k >= 2 && to_end && at < 204) {
            return Some(Form::Ts { size: size as u32, lead: lead as u32 });
        }
    }
    None
}

/// A pack header at `d[at..]`: its whole length (with stuffing) and the form of the stream it is of, MPEG-2's or
/// MPEG-1's; else None.
fn pack_head(d: &[u8], at: usize) -> Option<(usize, Form)> {
    let p = d.get(at..at + 12)?;
    if p[..4] != [0, 0, 1, 0xBA] {
        return None;
    }
    if p[4] >> 6 == 1 {
        let p = d.get(at..at + 14)?;
        // markers of Table 2-39
        if p[4] & 4 == 0 || p[6] & 4 == 0 || p[8] & 4 == 0 || p[9] & 1 == 0 || p[12] & 3 != 3 {
            return None;
        }
        return Some((14 + (p[13] & 7) as usize, Form::Ps));
    }
    // ISO/IEC 11172-1: '0010', the clock with its three markers, a marker, the rate, a marker
    let old = p[4] >> 4 == 2 && p[4] & 1 == 1 && p[6] & 1 == 1 && p[8] & 1 == 1 && p[9] & 0x80 != 0 && p[11] & 1 == 1;
    old.then_some((12, Form::OldPs))
}

/// Where a transport stream or program stream starts in the first octets of a file, and its form.
fn find_start(d: &[u8]) -> Option<(usize, Form)> {
    for at in 0..d.len().saturating_sub(4) {
        if d[at] == 0x47 || d.get(at + 4) == Some(&0x47) {
            if let Some(f) = ts_form_at(d, at, 8) {
                // the 192-octet form's sync is 4 octets in: the packet starts before it
                return Some((at, f));
            }
        }
        if d[at] == 0 && d[at + 1] == 0 && d[at + 2] == 1 && d[at + 3] == 0xBA {
            if let Some((n, form)) = pack_head(d, at) {
                // another start code where the pack header ends (a system header, a PES packet, a pack)
                if d.get(at + n..at + n + 3).is_none_or(|s| s == [0, 0, 1]) {
                    return Some((at, form));
                }
            }
        }
    }
    None
}

/// Whether the first octets of a file are an MPEG transport stream or program stream (junk before the first
/// packet allowed).
pub fn sniff(d: &[u8]) -> bool {
    find_start(d).is_some()
}

#[cfg(test)]
#[test]
fn random_octets_are_not_a_transport_stream() {
    // (one MP3, AAC, AC-3 or DTS file in 140 was: two sync bytes a packet apart at the end of what was read)
    let mut seed = 5u32;
    let mut random = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            })
            .collect()
    };
    let taken = (0..3000).filter(|_| sniff(&random(1500))).count();
    assert_eq!(taken, 0);
    // a short stream still is one: three packets, junk before them or not
    for junk in [0, 100] {
        let mut d = random(junk + 3 * 188);
        d[junk..].chunks_mut(188).for_each(|p| p[0] = 0x47);
        assert!(sniff(&d), "{junk} octets of junk");
    }
}

/// A section being put together for one PID.
#[derive(Default, Clone)]
struct SectionAsm {
    buf: Vec<u8>,
    cc: Option<u8>,
    on: bool,
}

/// Per-PID state of the scan at open.
#[derive(Default, Clone)]
struct ScanPid {
    cc: Option<u8>,
}

/// The codec of a PS stream (or a TS stream of private data) from its first payload octets.
fn sniff_es(sid_kind: Kind, d: &[u8]) -> (Es, u8) {
    if sid_kind == Kind::Video {
        // H.264 or HEVC NAL units, MPEG-1/2 or MPEG-4 Part 2 start codes
        let mut i = 0;
        let (mut h264, mut hevc) = (0, 0);
        while i + 5 <= d.len() {
            if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
                let b = d[i + 3];
                // these start codes have the forbidden bit of an H.264 or HEVC NAL header set: a sequence header
                // (MPEG-1/2), a visual object sequence or a VOP (MPEG-4 Part 2)
                match b {
                    0xB3 => return (Es::Mpeg2Video, 0),
                    0xB0 | 0xB6 => return (Es::Mpeg4Video, 0),
                    _ => {}
                }
                if b & 0x80 == 0 {
                    // HEVC: forbidden bit 0, VPS/SPS/PPS/AUD with layer 0 and temporal id plus one = 1
                    let t = (b >> 1) & 0x3F;
                    if (32..=35).contains(&t) && b & 1 == 0 && d[i + 4] == 1 {
                        hevc += 1;
                    }
                    let t4 = b & 0x1F;
                    if t4 == 7 || t4 == 9 && d[i + 4] & 0x1F == 0x10 {
                        h264 += 1;
                    }
                }
                i += 3;
            } else {
                i += 1;
            }
            if hevc + h264 >= 4 {
                break;
            }
        }
        return if hevc > h264 {
            (Es::Hevc, 0)
        } else if h264 > 0 {
            (Es::H264, 0)
        } else {
            (Es::Other, 0)
        };
    }
    // sound: the first sync word that a second one follows
    for i in 0..d.len().saturating_sub(8) {
        if d[i] == 0x0B && d[i + 1] == 0x77 {
            if let Some(s) = crate::sound::ac3::sync(&d[i..]) {
                if d.get(i + s.size..i + s.size + 2).is_none_or(|n| n == [0x0B, 0x77]) {
                    return (if s.eac3 { Es::Eac3 } else { Es::Ac3 }, 0);
                }
            }
        }
        if matches!(d[i], 0x7F | 0xFE | 0x1F | 0xFF) {
            if let Some(s) = crate::sound::dts::sync(&d[i..]) {
                let next = &d[(i + s.file_len).min(d.len())..];
                if next.len() < 16 || crate::sound::dts::sync(next).is_some() || crate::sound::dts::ext_len(next).is_some() {
                    return (Es::Dts, 0);
                }
            }
        }
        if d[i] == 0xFF && d[i + 1] & 0xE0 == 0xE0 {
            if let Some(h) = crate::sound::mpa::adts_header(&d[i..]) {
                if d.get(i + h.size..i + h.size + 2).is_none_or(|n| n[0] == 0xFF && n[1] & 0xF6 == 0xF0) {
                    return (Es::Adts, 0);
                }
            }
            if let Some(h) = crate::sound::mpa::mpa_header(&d[i..]) {
                if d.get(i + h.size..i + h.size + 2).is_none_or(|n| n[0] == 0xFF && n[1] & 0xE0 == 0xE0) {
                    return (Es::Mpa, h.layer);
                }
            }
            // layer I or II where the frames do not follow on (free format): the sync and the layer bits
            let layer = match (d[i + 1] >> 1) & 3 {
                2 => 2,
                3 => 1,
                _ => 0,
            };
            // the same header (but for the padding bit) recurring: at least 4 times in the data
            if layer > 0 && d[i + 1] & 0x18 != 0x08 && d[i + 2] >> 4 != 15 && d[i + 2] >> 4 != 0 && (d[i + 2] >> 2) & 3 != 3 {
                let key = [0xFF, d[i + 1], d[i + 2] & 0xFD];
                let n = d[i..].windows(3).filter(|w| w[0] == key[0] && w[1] == key[1] && w[2] & 0xFD == key[2]).take(4).count();
                if n >= 4 {
                    return (Es::Mpa, layer);
                }
            }
        }
    }
    (Es::Other, 0)
}

/// The codec of a TS stream from its stream_type and descriptors (Table 2-34; the user-private values 0x80 to
/// 0x87 as broadcasters and FFmpeg use them, checked against the data when the stream is opened).
fn ts_es(stream_type: u8, reg: Option<[u8; 4]>, tags: &[u8]) -> Es {
    match stream_type {
        0x01 | 0x02 => Es::Mpeg2Video,
        0x10 => Es::Mpeg4Video,
        0x1B => Es::H264,
        0x24 => Es::Hevc,
        0xEA => Es::Vc1,
        0x03 | 0x04 => Es::Mpa,
        0x0F => Es::Adts,
        0x11 => Es::Latm,
        0x80 => Es::BdLpcm,
        0x81 => Es::Ac3,
        0x83 => Es::TrueHd,
        0x84 | 0x87 => Es::Eac3,
        0x82 | 0x85 | 0x86 | 0x8A => Es::Dts,
        0x90 => Es::Pgs,
        0x06 if tags.contains(&0x59) => Es::DvbSub,
        0x06 => match reg.as_ref() {
            Some(b"Opus") => Es::Opus,
            Some(b"ULAW") => Es::Ulaw,
            Some(b"ALAW") => Es::Alaw,
            Some(b"AC-3") => Es::Ac3,
            Some(b"EAC3") => Es::Eac3,
            Some(b"DTS1" | b"DTS2" | b"DTS3") => Es::Dts,
            Some(b"HEVC") => Es::Hevc,
            Some(b"VC-1") => Es::Vc1,
            _ if tags.contains(&0x6A) => Es::Ac3,
            _ if tags.contains(&0x7A) => Es::Eac3,
            _ if tags.contains(&0x7B) => Es::Dts,
            _ => Es::Other,
        },
        _ => match reg.as_ref() {
            Some(b"HEVC") => Es::Hevc,
            Some(b"AC-3") => Es::Ac3,
            _ => Es::Other,
        },
    }
}

impl Mpeg {
    pub fn video(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.es.kind() == Kind::Video)
    }
    pub fn audio(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.es.kind() == Kind::Audio)
    }
    pub fn program(&self, number: u16) -> Option<&Program> {
        self.programs.iter().find(|p| p.number == number)
    }
    /// The container's name.
    pub fn container(&self) -> &'static str {
        match self.form {
            Form::Ts { size: 192, .. } => "M2TS",
            Form::Ts { .. } => "MPEG-TS",
            Form::Ps => "MPEG-PS",
            Form::OldPs => "MPEG-1 system stream",
        }
    }
    /// The program a stream belongs to: its start and end.
    pub fn span(&self, s: &Stream) -> (i64, i64) {
        self.program(s.program).map_or((0, 0), |p| (p.t0, p.end))
    }
    /// The duration of a stream's program, seconds.
    pub fn seconds(&self, s: &Stream) -> f64 {
        let (t0, end) = self.span(s);
        let frame = self.video().find(|v| v.program == s.program).map_or(0, |v| v.period);
        ((end - t0).max(0) + if end > t0 { frame } else { 0 }) as f64 / TICKS as f64
    }
    /// What a user should know about how the file was read (empty when nothing).
    pub fn note(&self) -> String {
        let mut v = Vec::new();
        if self.first > 0 {
            v.push(format!("{} octets of junk before the first {}: skipped", self.first, if self.form.packs() { "pack" } else { "packet" }));
        }
        if self.damage.any() {
            let span = if self.whole { "".to_string() } else { format!(" in the first {} MB and the last {} MB", HEAD_SCAN >> 20, TAIL_SCAN >> 20) };
            v.push(format!("damage found{span}: {}; damaged pictures and sound frames are skipped (the video to the next keyframe)", self.damage.describe()));
        }
        if self.jumps > 0 {
            v.push(format!("the time stamps jump {} time{} (a new time base): playing counts on across them, seeking may land off", self.jumps, if self.jumps == 1 { "" } else { "s" }));
        }
        if self.wrapped {
            v.push("the time stamps pass 2^33 (26.5 hours) and are counted on past it".into());
        }
        if self.programs.len() > 1 {
            v.push(format!("{} programs: the first plays, the others are listed", self.programs.len()));
        }
        v.join("; ")
    }
    /// The position in time (unwrapped ticks) a file offset suggests: for unwrapping time stamps read there.
    pub fn time_at(&self, program: u16, pos: u64) -> i64 {
        let Some(p) = self.program(program) else { return 0 };
        let span = (self.len - self.first).max(1) as f64;
        p.t0 + (((pos.saturating_sub(self.first)) as f64 / span) * (p.end - p.t0) as f64) as i64
    }
}

/// Reads a file's tables and streams: the start and, for a file up to `FULL_SCAN` (with `whole`), all of it.
pub fn read<R: Read + Seek>(r: &mut R) -> Result<Mpeg> {
    read_with(r, false)
}

pub fn read_with<R: Read + Seek>(r: &mut R, whole: bool) -> Result<Mpeg> {
    let len = io(r.seek(SeekFrom::End(0)))?;
    let mut head = vec![0u8; SYNC_SEARCH.min(len) as usize];
    let n = read_at(r, 0, &mut head)?;
    head.truncate(n);
    let Some((first, form)) = find_start(&head) else { return Err("not an MPEG transport stream or program stream".into()) };
    let mut m = Mpeg { form, first: first as u64, len, programs: Vec::new(), streams: Vec::new(), damage: Damage::default(), jumps: 0, rate: 0.0, whole: false, wrapped: false, program_map: false };
    let whole = whole && len <= FULL_SCAN;
    match form {
        Form::Ts { .. } => scan_ts(r, &mut m, whole)?,
        Form::Ps | Form::OldPs => scan_ps(r, &mut m, whole)?,
    }
    finish(&mut m)?;
    Ok(m)
}

/// Unwrapping during a scan: one running clock for the file.
struct Clock {
    near: Option<i64>,
    jumps: u64,
    wrapped: bool,
    /// The next time stamp is the first after a move (to the end of the file): not counted as a jump.
    fresh: bool,
}

impl Clock {
    fn new() -> Clock {
        Clock { near: None, jumps: 0, wrapped: false, fresh: true }
    }
    fn place(&mut self, raw: i64) -> i64 {
        let near = *self.near.get_or_insert(raw);
        let v = unwrap(raw, near);
        self.wrapped |= !(0..WRAP).contains(&v);
        if (v - near).abs() > JUMP && !self.fresh {
            self.jumps += 1;
        }
        self.fresh = false;
        self.near = Some(v);
        v
    }
    /// Moving to `pos`: the time the octets read so far suggest for it (to unwrap what is read there).
    fn moved(&mut self, from: Option<(u64, i64)>, to: (u64, i64), pos: u64) {
        if let Some((p0, t0)) = from {
            if to.1 > t0 && to.0 > p0 {
                let rate = (to.0 - p0) as f64 / (to.1 - t0) as f64;
                self.near = Some(to.1 + ((pos.saturating_sub(to.0)) as f64 / rate) as i64);
            }
        }
        self.fresh = true;
    }
}

/// Records a PES packet's time stamp and first payload for a stream.
fn note_pes(s: &mut Stream, pts: Option<i64>, payload: &[u8], clock: &mut Clock, head: bool) {
    s.pes += 1;
    if let Some(raw) = pts {
        let t = clock.place(raw);
        if head && s.first.is_none_or(|f| t < f) {
            s.first = Some(t);
        }
        s.last = Some(s.last.map_or(t, |l| l.max(t)));
        if head && s.times.len() < PERIOD_SAMPLES {
            s.times.push(t);
        }
    }
    if head && s.sniff.len() < SNIFF {
        let k = (SNIFF - s.sniff.len()).min(payload.len());
        s.sniff.extend_from_slice(&payload[..k]);
    }
}

/// The payload of a PS private stream 1 PES packet after its sub-stream header, and the sub-stream number.
fn private1(payload: &[u8]) -> Option<(u8, usize)> {
    let sub = *payload.first()?;
    let skip = match sub {
        0x80..=0x8F => 4,
        0xA0..=0xA7 => 7,
        _ => 1,
    };
    (payload.len() >= skip).then_some((sub, skip))
}

fn scan_ts<R: Read + Seek>(r: &mut R, m: &mut Mpeg, whole: bool) -> Result<()> {
    let Form::Ts { size, lead } = m.form else { unreachable!() };
    let (size, lead) = (size as u64, lead as u64);
    let mut win = Win::new();
    let mut sections: std::collections::HashMap<u16, SectionAsm> = Default::default();
    let mut pids: std::collections::HashMap<u16, ScanPid> = Default::default();
    // PES packets seen before the map says whose they are: their first time stamp and payload, by PID
    let mut early: std::collections::HashMap<u16, Stream> = Default::default();
    let mut clock = Clock::new();
    let end_head = if whole { m.len } else { (m.first + HEAD_SCAN).min(m.len) };
    let mut pos = m.first;
    let mut pat_seen = false;
    let mut damage = Damage::default();
    let mut bytes_at_first: Option<(u64, i64)> = None;
    let mut last_time = (0u64, 0i64);
    let mut head = true;
    let mut tail_from = None;
    loop {
        let stop = if head { end_head } else { m.len };
        if pos + size > stop {
            if head && !whole && m.len > end_head {
                // the end of the file: from TAIL_SCAN before it (not before where the head stopped)
                head = false;
                let from = m.len.saturating_sub(TAIL_SCAN).max(pos);
                let mut d = vec![0u8; (SYNC_SEARCH.min(m.len - from)) as usize];
                let n = read_at(r, from, &mut d)?;
                d.truncate(n);
                match (0..n).find(|&i| ts_form_at(&d, i, 5) == Some(m.form)) {
                    Some(i) => {
                        pos = from + i as u64;
                        tail_from = Some(pos);
                        clock.moved(bytes_at_first, last_time, pos);
                        for p in pids.values_mut() {
                            p.cc = None;
                        }
                        for s in sections.values_mut() {
                            s.on = false;
                        }
                        continue;
                    }
                    None => break,
                }
            }
            // the end: octets left over are a packet cut short
            damage.cut = m.len.saturating_sub(pos);
            break;
        }
        let pk: [u8; 188] = {
            let d = win.get(r, pos, (size as usize).max(188 + lead as usize))?;
            if d.len() < (lead as usize + 188) {
                break;
            }
            d[lead as usize..lead as usize + 188].try_into().unwrap()
        };
        if pk[0] != 0x47 {
            // lost sync: the next place the sync byte recurs
            let from = pos + 1;
            let d = win.get(r, from, (SYNC_SEARCH as usize).min((m.len - from) as usize))?.to_vec();
            match (0..d.len()).find(|&i| ts_form_at(&d, i, 5) == Some(m.form)) {
                Some(i) => {
                    damage.resyncs += 1;
                    damage.skipped += i as u64 + 1;
                    pos = from + i as u64;
                    for p in pids.values_mut() {
                        p.cc = None;
                    }
                    continue;
                }
                None => break,
            }
        }
        let here = pos;
        pos += size;
        let tei = pk[1] & 0x80 != 0;
        let pusi = pk[1] & 0x40 != 0;
        let pid = (((pk[1] & 0x1F) as u16) << 8) | pk[2] as u16;
        let afc = (pk[3] >> 4) & 3;
        let cc = pk[3] & 15;
        if pid == 0x1FFF || afc == 0 {
            continue;
        }
        if tei {
            damage.tei += 1;
            pids.entry(pid).or_default().cc = None;
            continue;
        }
        let mut at = 4usize;
        let mut disc = false;
        if afc & 2 != 0 {
            let alen = pk[4] as usize;
            if alen > 183 {
                damage.bad_pes += 1;
                continue;
            }
            if alen > 0 {
                disc = pk[5] & 0x80 != 0;
            }
            at = 5 + alen;
        }
        if afc & 1 == 0 || at > 188 {
            continue;
        }
        let st = pids.entry(pid).or_default();
        if let Some(last) = st.cc {
            if cc == last {
                // a duplicate packet (2.4.3.3)
                continue;
            }
            if cc != (last + 1) & 15 {
                if disc {
                    damage.discontinuities += 1;
                } else {
                    damage.cc_errors += 1;
                }
            }
        }
        st.cc = Some(cc);
        let payload = &pk[at..];
        // the tables: the PAT on PID 0, each program's map on its PID
        let is_pmt = m.programs.iter().any(|p| p.pmt_pid == pid);
        if pid == 0 || is_pmt {
            let sa = sections.entry(pid).or_default();
            let mut data = payload;
            if pusi {
                let ptr = *data.first().unwrap_or(&0) as usize;
                if 1 + ptr > data.len() {
                    sa.on = false;
                    continue;
                }
                // the end of the section in progress, then a new one
                if sa.on {
                    sa.buf.extend_from_slice(&data[1..1 + ptr]);
                    take_sections(m, pid, sa, &mut pat_seen, &mut damage);
                }
                sa.buf.clear();
                sa.on = true;
                data = &data[1 + ptr..];
            } else if !sa.on || sa.cc.is_some_and(|c| (c + 1) & 15 != cc) {
                sa.on = false;
                continue;
            }
            sa.cc = Some(cc);
            if sa.buf.len() < 8192 {
                sa.buf.extend_from_slice(data);
            }
            take_sections(m, pid, sa, &mut pat_seen, &mut damage);
            continue;
        }
        if !pusi {
            // the rest of a PES packet: the first packets' payload is kept whole for telling the codec
            if head {
                let s = match m.streams.iter_mut().position(|s| s.pid == pid) {
                    Some(i) => Some(&mut m.streams[i]),
                    None => early.get_mut(&pid),
                };
                if let Some(s) = s.filter(|s| s.pes > 0 && s.sniff.len() < SNIFF) {
                    let k = (SNIFF - s.sniff.len()).min(payload.len());
                    s.sniff.extend_from_slice(&payload[..k]);
                }
            }
            continue;
        }
        let Some(h) = pes_head(payload) else {
            if payload.len() >= 3 && payload[..3] == [0, 0, 1] && payload.len() >= 9 {
                damage.bad_pes += 1;
            }
            continue;
        };
        let body = &payload[h.payload.min(payload.len())..];
        let s = match m.streams.iter_mut().position(|s| s.pid == pid) {
            Some(i) => &mut m.streams[i],
            None => {
                if early.len() >= MAX_STREAMS && !early.contains_key(&pid) {
                    continue;
                }
                early.entry(pid).or_insert_with(|| Stream::new(0, pid, None, 0))
            }
        };
        note_pes(s, h.pts.or(h.dts), body, &mut clock, head);
        if let Some(raw) = h.pts.or(h.dts) {
            let t = clock.near.unwrap_or(raw);
            if head {
                bytes_at_first.get_or_insert((here, t));
            }
            if head {
                last_time = (here, t);
            }
        }
    }
    m.damage.add(&damage);
    m.jumps = clock.jumps;
    m.wrapped = clock.wrapped;
    m.whole = m.len <= end_head;
    let _ = tail_from;
    if let Some((p0, t0)) = bytes_at_first {
        if last_time.1 > t0 {
            m.rate = (last_time.0 - p0) as f64 / (last_time.1 - t0) as f64;
        }
    }
    // streams seen before their program's map was read
    for s in &mut m.streams {
        if let Some(e) = early.remove(&s.pid) {
            s.first = match (s.first, e.first) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            s.last = s.last.max(e.last);
            s.pes += e.pes;
            let mut sn = e.sniff;
            sn.extend_from_slice(&s.sniff);
            sn.truncate(SNIFF);
            s.sniff = sn;
            let mut t = e.times;
            t.extend_from_slice(&s.times);
            t.truncate(PERIOD_SAMPLES);
            s.times = t;
        }
    }
    if !pat_seen {
        return Err("damaged transport stream: no program association table in its first megabytes".into());
    }
    if m.programs.iter().all(|p| !p.pmt_seen) {
        return Err("damaged transport stream: no program map table in its first megabytes".into());
    }
    m.programs.retain(|p| p.pmt_seen);
    Ok(())
}

/// Complete sections in a PID's buffer: the PAT adds programs, a program map adds its streams.
fn take_sections(m: &mut Mpeg, pid: u16, sa: &mut SectionAsm, pat_seen: &mut bool, damage: &mut Damage) {
    loop {
        let b = &sa.buf;
        if b.is_empty() || b[0] == 0xFF {
            sa.buf.clear();
            sa.on = false;
            return;
        }
        if b.len() < 3 {
            return;
        }
        let n = ((((b[1] & 0x0F) as usize) << 8) | b[2] as usize) + 3;
        if !(12..=4096).contains(&n) {
            sa.buf.clear();
            sa.on = false;
            return;
        }
        if b.len() < n {
            return;
        }
        let sec: Vec<u8> = b[..n].to_vec();
        sa.buf.drain(..n);
        if crc32(&sec) != 0 {
            damage.bad_sections += 1;
            continue;
        }
        // current_next_indicator: a table not yet in force is not read
        if sec[5] & 1 == 0 {
            continue;
        }
        match (pid, sec[0]) {
            (0, 0x00) => {
                *pat_seen = true;
                let mut k = 8;
                while k + 4 <= n - 4 {
                    let number = u16::from_be_bytes([sec[k], sec[k + 1]]);
                    let ppid = (((sec[k + 2] & 0x1F) as u16) << 8) | sec[k + 3] as u16;
                    k += 4;
                    if number == 0 || m.programs.iter().any(|p| p.number == number) || m.programs.len() >= MAX_PROGRAMS {
                        continue;
                    }
                    m.programs.push(Program { number, pmt_pid: ppid, pcr_pid: 0x1FFF, t0: 0, end: 0, pmt_seen: false });
                }
            }
            (_, 0x02) => {
                let number = u16::from_be_bytes([sec[3], sec[4]]);
                let Some(pi) = m.programs.iter().position(|p| p.number == number && p.pmt_pid == pid) else { continue };
                if m.programs[pi].pmt_seen {
                    continue;
                }
                m.programs[pi].pmt_seen = true;
                m.programs[pi].pcr_pid = (((sec[8] & 0x1F) as u16) << 8) | sec[9] as u16;
                let pil = (((sec[10] & 0x0F) as usize) << 8) | sec[11] as usize;
                let mut k = 12 + pil;
                while k + 5 <= n - 4 {
                    let st = sec[k];
                    let epid = (((sec[k + 1] & 0x1F) as u16) << 8) | sec[k + 2] as u16;
                    let il = (((sec[k + 3] & 0x0F) as usize) << 8) | sec[k + 4] as usize;
                    let desc = &sec[(k + 5).min(n - 4)..(k + 5 + il).min(n - 4)];
                    k += 5 + il;
                    if m.streams.len() >= MAX_STREAMS || m.streams.iter().any(|s| s.pid == epid) {
                        continue;
                    }
                    let mut s = Stream::new(number, epid, None, st);
                    let mut tags = Vec::new();
                    let mut d = 0;
                    while d + 2 <= desc.len() {
                        let (tag, dl) = (desc[d], desc[d + 1] as usize);
                        let body = &desc[d + 2..(d + 2 + dl).min(desc.len())];
                        tags.push(tag);
                        match tag {
                            0x05 if body.len() >= 4 => s.registration = Some([body[0], body[1], body[2], body[3]]),
                            0x0A if body.len() >= 3 => s.language = body[..3].iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect(),
                            // the subtitling descriptor's first entry: ISO 639 language, type, pages
                            0x59 if body.len() >= 3 && s.language.is_empty() => s.language = body[..3].iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect(),
                            _ => {}
                        }
                        d += 2 + dl;
                    }
                    s.es = ts_es(st, s.registration, &tags);
                    m.streams.push(s);
                }
            }
            _ => {}
        }
    }
}

fn scan_ps<R: Read + Seek>(r: &mut R, m: &mut Mpeg, whole: bool) -> Result<()> {
    let mut win = Win::new();
    let mut clock = Clock::new();
    let mut damage = Damage::default();
    let end_head = if whole { m.len } else { (m.first + HEAD_SCAN).min(m.len) };
    let mut pos = m.first;
    let mut head = true;
    let mut types: Vec<(u8, u8)> = Vec::new();
    let mut first_time: Option<(u64, i64)> = None;
    let mut last_time = (0u64, 0i64);
    let mut tail = false;
    m.programs.push(Program { number: 0, pmt_pid: 0, pcr_pid: 0, t0: 0, end: 0, pmt_seen: true });
    loop {
        let stop = if head { end_head } else { m.len };
        if pos + 4 > stop {
            if head && m.len > end_head {
                head = false;
                tail = true;
                let from = m.len.saturating_sub(TAIL_SCAN).max(pos);
                match ps_resync(r, &mut win, from, m.len)? {
                    Some(p) => {
                        pos = p;
                        clock.moved(first_time, last_time, pos);
                        continue;
                    }
                    None => break,
                }
            }
            break;
        }
        let d = win.get(r, pos, 6)?.to_vec();
        if d.len() < 4 {
            break;
        }
        if d[..3] != [0, 0, 1] {
            match ps_resync(r, &mut win, pos + 1, m.len)? {
                Some(p) => {
                    damage.resyncs += 1;
                    damage.skipped += p - pos;
                    pos = p;
                    continue;
                }
                None => break,
            }
        }
        let sid = d[3];
        match sid {
            0xBA => {
                let h = win.get(r, pos, 14)?.to_vec();
                match pack_head(&h, 0) {
                    Some((n, _)) => pos += n as u64,
                    None => {
                        // damaged pack header: on to the next start code
                        pos += 4;
                        damage.resyncs += 1;
                    }
                }
                continue;
            }
            0xB9 => {
                pos += 4;
                continue;
            }
            0x00..=0xB8 => {
                match ps_resync(r, &mut win, pos + 1, m.len)? {
                    Some(p) => {
                        damage.resyncs += 1;
                        damage.skipped += p - pos;
                        pos = p;
                    }
                    None => break,
                }
                continue;
            }
            _ => {}
        }
        if d.len() < 6 {
            break;
        }
        let n = u16::from_be_bytes([d[4], d[5]]) as usize;
        let body = win.get(r, pos, 6 + n)?.to_vec();
        let here = pos;
        pos += 6 + n as u64;
        if body.len() < 6 + n {
            damage.bad_pes += 1;
        }
        match sid {
            0xBB => continue,
            0xBC => {
                // the program stream map (Table 2-41), CRC-checked
                if body.len() == 6 + n && n >= 10 && crc32(&body) == 0 {
                    m.program_map = true;
                    let pil = u16::from_be_bytes([body[8], body[9]]) as usize;
                    let mut k = 10 + pil;
                    if k + 2 > body.len() {
                        continue;
                    }
                    let esl = u16::from_be_bytes([body[k], body[k + 1]]) as usize;
                    k += 2;
                    let end = (k + esl).min(body.len().saturating_sub(4));
                    while k + 4 <= end {
                        let (st, esid) = (body[k], body[k + 1]);
                        let il = u16::from_be_bytes([body[k + 2], body[k + 3]]) as usize;
                        if !types.iter().any(|t| t.1 == esid) {
                            types.push((st, esid));
                        }
                        k += 4 + il;
                    }
                } else if body.len() == 6 + n {
                    damage.bad_sections += 1;
                }
                continue;
            }
            0xBE | 0xBF | 0xF0..=0xFF if sid != 0xFD => continue,
            _ => {}
        }
        let Some(h) = m.form.packet_head(&body) else {
            damage.bad_pes += 1;
            continue;
        };
        let payload = &body[h.payload.min(body.len())..];
        let (sub, skip) = if sid == 0xBD {
            match private1(payload) {
                Some(x) => (Some(x.0), x.1),
                None => continue,
            }
        } else {
            (None, 0)
        };
        let kind = match sid {
            0xC0..=0xDF => Kind::Audio,
            0xE0..=0xEF => Kind::Video,
            0xBD => match sub {
                Some(0x80..=0x8F | 0xA0..=0xA7) => Kind::Audio,
                Some(0x20..=0x3F) => Kind::Subtitle,
                _ => Kind::Other,
            },
            _ => Kind::Other,
        };
        if kind == Kind::Other {
            continue;
        }
        let idx = match m.streams.iter().position(|s| s.pid == sid as u16 && s.sub == sub) {
            Some(i) => i,
            None => {
                if m.streams.len() >= MAX_STREAMS {
                    continue;
                }
                let mut s = Stream::new(0, sid as u16, sub, 0);
                if let (Some(0xA0..=0xA7), Some(&b)) = (sub, payload.get(5)) {
                    s.lpcm = Lpcm::parse(b);
                }
                m.streams.push(s);
                m.streams.len() - 1
            }
        };
        let s = &mut m.streams[idx];
        note_pes(s, h.pts, &payload[skip.min(payload.len())..], &mut clock, head);
        if let Some(_raw) = h.pts {
            let t = clock.near.unwrap_or(0);
            if head {
                first_time.get_or_insert((here, t));
                last_time = (here, t);
            }
        }
    }
    let _ = tail;
    m.damage.add(&damage);
    m.jumps = clock.jumps;
    m.wrapped = clock.wrapped;
    m.whole = m.len <= end_head;
    if let Some((p0, t0)) = first_time {
        if last_time.1 > t0 {
            m.rate = (last_time.0 - p0) as f64 / (last_time.1 - t0) as f64;
        }
    }
    // the codecs: from the map's stream types where there is one, else from the data
    for s in &mut m.streams {
        let st = types.iter().find(|t| t.1 as u16 == s.pid && s.sub.is_none()).map(|t| t.0);
        s.stream_type = st.unwrap_or(0);
        s.es = match (s.pid as u8, s.sub) {
            (0xBD, Some(0x80..=0x87)) => Es::Ac3,
            (0xBD, Some(0x88..=0x8F)) => Es::Dts,
            (0xBD, Some(0xA0..=0xA7)) => Es::DvdLpcm,
            (0xBD, Some(0x20..=0x3F)) => Es::DvdSub,
            _ => match st.map(|t| ts_es(t, None, &[])) {
                Some(es) if es != Es::Other => es,
                _ => Es::Other,
            },
        };
    }
    if m.streams.is_empty() {
        return Err("damaged program stream: no audio or video packets in its first megabytes".into());
    }
    Ok(())
}

/// The next pack or PES start code at or after `from` (within `SYNC_SEARCH`) whose header parses.
fn ps_resync<R: Read + Seek>(r: &mut R, win: &mut Win, from: u64, len: u64) -> Result<Option<u64>> {
    let n = (SYNC_SEARCH.min(len.saturating_sub(from))) as usize;
    let d = win.get(r, from, n)?.to_vec();
    let mut i = 0;
    while i + 14 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            let sid = d[i + 3];
            let ok = match sid {
                0xBA => pack_head(&d, i).is_some(),
                0xBB | 0xBC | 0xBE | 0xBF => true,
                0xBD | 0xC0..=0xEF | 0xFD => pes_head(&d[i..]).or_else(|| old_packet_head(&d[i..])).is_some(),
                _ => false,
            };
            if ok {
                return Ok(Some(from + i as u64));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(None)
}

/// After the scan: each stream's codec checked against its data, the picture period, each program's span.
fn finish(m: &mut Mpeg) -> Result<()> {
    for s in &mut m.streams {
        // what the data says: the stream type names the codec family, the data the details (AC-3 or E-AC-3,
        // the MPEG audio layer); a PS stream without a map, or private data in a TS, is known from its data
        let ps_video = m.form.packs() && (0xE0..=0xEF).contains(&s.pid) && s.sub.is_none();
        let ps_audio = m.form.packs() && (0xC0..=0xDF).contains(&s.pid) && s.sub.is_none();
        match s.es {
            Es::Mpa | Es::Ac3 | Es::Eac3 | Es::Dts | Es::Adts => {
                // the data settles AC-3 against E-AC-3 and the MPEG audio layer, never the family
                let (es, layer) = sniff_es(Kind::Audio, &s.sniff);
                let family = |e: Es| match e {
                    Es::Ac3 | Es::Eac3 => 1,
                    e => e as u8 + 2,
                };
                if es != Es::Other && family(es) == family(s.es) {
                    s.es = es;
                    s.layer = layer;
                }
            }
            Es::Other if ps_video => s.es = sniff_es(Kind::Video, &s.sniff).0,
            Es::Other if ps_audio || s.stream_type == 0x06 || s.stream_type == 0 => {
                let (es, layer) = sniff_es(Kind::Audio, &s.sniff);
                s.es = es;
                s.layer = layer;
            }
            _ => {}
        }
        // the picture period: the commonest step between the first time stamps (in presentation order)
        if s.es.kind() == Kind::Video {
            let mut t = s.times.clone();
            t.sort_unstable();
            t.dedup();
            let mut d: Vec<i64> = t.windows(2).map(|w| w[1] - w[0]).filter(|&d| d > 0 && d < 10 * TICKS).collect();
            d.sort_unstable();
            let mut best = (0usize, 0i64);
            let mut i = 0;
            while i < d.len() {
                let n = d[i..].iter().take_while(|&&x| x == d[i]).count();
                if n > best.0 {
                    best = (n, d[i]);
                }
                i += n;
            }
            s.period = best.1;
        }
        s.sniff = Vec::new();
        s.times = Vec::new();
    }
    for p in &mut m.programs {
        let mine = m.streams.iter().filter(|s| s.program == p.number && s.es.kind() != Kind::Other);
        let (mut t0, mut end) = (None::<i64>, None::<i64>);
        for s in mine {
            if let Some(f) = s.first {
                t0 = Some(t0.map_or(f, |t| t.min(f)));
            }
            if let Some(l) = s.last {
                end = Some(end.map_or(l, |e| e.max(l)));
            }
        }
        p.t0 = t0.unwrap_or(0);
        p.end = end.unwrap_or(p.t0).max(p.t0);
    }
    Ok(())
}

// ---- reading PES packets --------------------------------------------------------------------------------------

/// A PES packet's payload (after its header and, for PS private stream 1, the sub-stream header).
#[derive(Clone, Debug, Default)]
pub struct Pes {
    /// `Stream::key`.
    pub key: u32,
    /// 33-bit time stamps as coded.
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub data: Vec<u8>,
    /// Where reading may restart to get this packet again: its first TS packet, or its PS start code.
    pub pos: u64,
    /// The random_access_indicator of its first TS packet.
    pub rai: bool,
    /// Data of the packet was lost (a continuity gap, a transport error, cut short).
    pub damaged: bool,
    /// Data of the stream may have been lost just before the packet (a loss of sync in a program stream): what
    /// was in progress there is damaged.
    pub lost_before: bool,
    /// The DVD LPCM header's format octet.
    pub lpcm: Option<u8>,
    /// Where in `data` octets of a damaged packet were lost (transport streams: the payload of TS packets lost or
    /// left out); a damaged packet with none here lost data at an unknown place.
    pub holes: Vec<usize>,
    /// Marked by its writer as a picture that lost data before it was written (rtsp::mux::DAMAGED: slices left out,
    /// what is there whole).
    pub incomplete: bool,
}

/// A PES packet being put together from TS packets.
#[derive(Default)]
struct Asm {
    pid: u16,
    cc: Option<u8>,
    on: bool,
    buf: Vec<u8>,
    pos: u64,
    rai: bool,
    damaged: bool,
    /// Where in `buf` data was lost.
    holes: Vec<usize>,
    /// The first packet carried rtsp::mux::DAMAGED.
    marked: bool,
}

impl Asm {
    /// Data of the packet in progress was lost here (a continuity gap, a packet left out).
    fn lose(&mut self) {
        if self.on {
            self.damaged = true;
            if self.holes.last() != Some(&self.buf.len()) && self.holes.len() < 64 {
                self.holes.push(self.buf.len());
            }
        }
    }
}

/// The picture size in an MPEG-1/2 video stream's first sequence header (00 00 01 B3: 12-bit width, 12-bit
/// height), from its first PES packets; None when there is none there.
pub fn mpeg2_size<R: Read + Seek>(r: &mut R, m: &Mpeg, s: &Stream) -> Result<Option<(u32, u32)>> {
    let mut pes = PesReader::new(m, &[s]);
    let mut tail: Vec<u8> = Vec::new();
    for _ in 0..64 {
        let Some(p) = pes.next(r)? else { break };
        tail.extend_from_slice(&p.data);
        if let Some(i) = tail.windows(4).position(|w| w == [0, 0, 1, 0xB3]) {
            if let Some(b) = tail.get(i + 4..i + 7) {
                let (w, h) = ((b[0] as u32) << 4 | (b[1] as u32) >> 4, (b[1] as u32 & 15) << 8 | b[2] as u32);
                return Ok((w > 0 && h > 0).then_some((w, h)));
            }
        }
        // keep only what a header split over two packets needs
        let keep = tail.len().saturating_sub(6);
        tail.drain(..keep);
    }
    Ok(None)
}

/// PES packets of chosen streams, in file order.
pub struct PesReader {
    form: Form,
    first: u64,
    len: u64,
    pub pos: u64,
    keys: Vec<u32>,
    /// Streams whose next packet follows a loss of sync (program streams).
    lost: Vec<u32>,
    asm: Vec<Asm>,
    ready: VecDeque<Pes>,
    win: Win,
    pub damage: Damage,
    ended: bool,
    /// A position to stop at (a seek's probe), else the end of the file.
    pub limit: u64,
}

impl PesReader {
    pub fn new(m: &Mpeg, streams: &[&Stream]) -> PesReader {
        let keys: Vec<u32> = streams.iter().map(|s| s.key()).collect();
        let asm = match m.form {
            Form::Ts { .. } => streams.iter().map(|s| Asm { pid: s.pid, ..Default::default() }).collect(),
            Form::Ps | Form::OldPs => Vec::new(),
        };
        PesReader { form: m.form, first: m.first, len: m.len, pos: m.first, keys, lost: Vec::new(), asm, ready: VecDeque::new(), win: Win::new(), damage: Damage::default(), ended: false, limit: m.len }
    }

    /// Reading starts again at `pos` (a packet boundary, or any position in a PS: the next start code).
    pub fn restart(&mut self, pos: u64) {
        self.pos = pos.max(self.first).min(self.len);
        self.lost.clear();
        if let Form::Ts { size, .. } = self.form {
            // packet aligned from the first packet
            let k = (self.pos - self.first) / size as u64;
            self.pos = self.first + k * size as u64;
        }
        for a in &mut self.asm {
            a.cc = None;
            a.on = false;
            a.buf.clear();
            a.damaged = false;
            a.holes.clear();
        }
        self.ready.clear();
        self.ended = false;
        self.limit = self.len;
    }

    pub fn next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<Pes>> {
        loop {
            if let Some(p) = self.ready.pop_front() {
                return Ok(Some(p));
            }
            if self.ended {
                return Ok(None);
            }
            match self.form {
                Form::Ts { size, lead } => self.ts_packet(r, size as u64, lead as usize)?,
                Form::Ps | Form::OldPs => self.ps_packet(r)?,
            }
        }
    }

    fn emit(&mut self, i: usize) {
        let a = &mut self.asm[i];
        if !a.on {
            return;
        }
        a.on = false;
        let buf = std::mem::take(&mut a.buf);
        let mut holes = std::mem::take(&mut a.holes);
        let (pos, rai, mut damaged, pid, a_marked) = (a.pos, a.rai, a.damaged, a.pid, a.marked);
        let Some(h) = pes_head(&buf) else {
            self.damage.bad_pes += 1;
            return;
        };
        let mut data = buf;
        let end = match h.len {
            Some(n) => {
                if data.len() < 6 + n {
                    damaged = true;
                    self.damage.bad_pes += 1;
                    holes.push(data.len());
                }
                (6 + n).min(data.len())
            }
            None => data.len(),
        };
        data.truncate(end);
        let head = h.payload.min(data.len());
        data.drain(..head);
        // the holes where they are in the payload (one in the header: at its start)
        let holes: Vec<usize> = holes.iter().map(|&x| x.saturating_sub(head).min(data.len())).collect();
        self.ready.push_back(Pes { key: (pid as u32) << 8, pts: h.pts, dts: h.dts, data, pos, rai, damaged, lost_before: false, lpcm: None, holes, incomplete: a_marked });
    }

    fn flush(&mut self) {
        for i in 0..self.asm.len() {
            self.emit(i);
        }
        self.ended = true;
    }

    fn ts_packet<R: Read + Seek>(&mut self, r: &mut R, size: u64, lead: usize) -> Result<()> {
        if self.pos + size > self.limit.min(self.len) {
            // the last packet may lack the parity or trailing octets of its form
            if self.pos + lead as u64 + 188 > self.limit.min(self.len) {
                // octets left at the end of the file: a packet cut short, so the file was cut, and every PES
                // packet still open may lack its end (one without a length cannot show it)
                let left = self.len.saturating_sub(self.pos);
                if self.limit >= self.len && left > 0 {
                    for a in self.asm.iter_mut().filter(|a| a.on) {
                        a.lose();
                    }
                    self.damage.cut = left;
                }
                self.flush();
                return Ok(());
            }
        }
        let pk: [u8; 188] = {
            let d = self.win.get(r, self.pos, size as usize)?;
            if d.len() < lead + 188 {
                self.flush();
                return Ok(());
            }
            d[lead..lead + 188].try_into().unwrap()
        };
        if pk[0] != 0x47 {
            let from = self.pos + 1;
            let n = (SYNC_SEARCH.min(self.len - from)) as usize;
            let d = self.win.get(r, from, n)?.to_vec();
            let form = self.form;
            match (0..d.len()).find(|&i| ts_form_at(&d, i, 5) == Some(form)) {
                Some(i) => {
                    self.damage.resyncs += 1;
                    self.damage.skipped += i as u64 + 1;
                    self.pos = from + i as u64;
                    // a packet of any stream may have been lost
                    for a in &mut self.asm {
                        a.lose();
                        a.cc = None;
                    }
                }
                None => self.flush(),
            }
            return Ok(());
        }
        let here = self.pos;
        self.pos += size;
        let pid = (((pk[1] & 0x1F) as u16) << 8) | pk[2] as u16;
        let Some(i) = self.asm.iter().position(|a| a.pid == pid) else { return Ok(()) };
        let afc = (pk[3] >> 4) & 3;
        let cc = pk[3] & 15;
        if afc == 0 {
            return Ok(());
        }
        if pk[1] & 0x80 != 0 {
            // transport_error_indicator: the packet's data is not to be trusted
            self.damage.tei += 1;
            let a = &mut self.asm[i];
            a.lose();
            a.cc = None;
            return Ok(());
        }
        let pusi = pk[1] & 0x40 != 0;
        let (mut at, mut disc, mut rai, mut marked) = (4usize, false, false, false);
        if afc & 2 != 0 {
            let alen = pk[4] as usize;
            if alen > 183 {
                let a = &mut self.asm[i];
                a.lose();
                return Ok(());
            }
            if alen > 0 {
                let f = pk[5];
                disc = f & 0x80 != 0;
                rai = f & 0x40 != 0;
                if f & 0x02 != 0 {
                    // transport_private_data after the PCR, OPCR and splice_countdown that are there
                    let p = 6 + if f & 0x10 != 0 { 6 } else { 0 } + if f & 0x08 != 0 { 6 } else { 0 } + if f & 0x04 != 0 { 1 } else { 0 };
                    let n = pk.get(p).copied().unwrap_or(0) as usize;
                    marked = p + 1 + n <= 5 + alen && pk.get(p + 1..p + 1 + n) == Some(&crate::rtsp::mux::DAMAGED[..]);
                }
            }
            at = 5 + alen;
        }
        if afc & 1 == 0 || at >= 188 {
            return Ok(());
        }
        {
            let a = &mut self.asm[i];
            if let Some(last) = a.cc {
                if cc == last && !disc {
                    return Ok(()); // a duplicate packet
                }
                if cc != (last + 1) & 15 {
                    if disc {
                        self.damage.discontinuities += 1;
                    } else {
                        self.damage.cc_errors += 1;
                        a.lose();
                    }
                }
            }
            a.cc = Some(cc);
        }
        if pusi {
            self.emit(i);
            let a = &mut self.asm[i];
            a.on = true;
            a.buf.clear();
            a.pos = here;
            a.rai = rai;
            a.marked = marked;
            a.damaged = false;
            a.holes.clear();
        }
        let a = &mut self.asm[i];
        if !a.on {
            return Ok(());
        }
        if a.buf.len() + (188 - at) > MAX_PES {
            a.lose();
            return Ok(());
        }
        a.buf.extend_from_slice(&pk[at..]);
        // a bounded PES packet ends when its length is in
        if a.buf.len() >= 6 {
            let n = u16::from_be_bytes([a.buf[4], a.buf[5]]) as usize;
            if n > 0 && a.buf.len() >= 6 + n {
                self.emit(i);
            }
        }
        Ok(())
    }

    fn ps_packet<R: Read + Seek>(&mut self, r: &mut R) -> Result<()> {
        let stop = self.limit.min(self.len);
        if self.pos + 4 > stop {
            // the end after data was lost (a loss of sync, the last packet cut short): what each stream had
            // in progress may lack its end
            if stop >= self.len {
                for key in std::mem::take(&mut self.lost) {
                    self.ready.push_back(Pes { key, pts: None, dts: None, data: Vec::new(), pos: self.pos, rai: false, damaged: false, lost_before: true, lpcm: None, holes: Vec::new(), incomplete: false });
                }
            }
            self.ended = true;
            return Ok(());
        }
        let d = self.win.get(r, self.pos, 6)?.to_vec();
        if d.len() < 4 || d[..3] != [0, 0, 1] || matches!(d[3], 0x00..=0xB8) && d[3] != 0xB9 {
            match ps_resync(r, &mut self.win, self.pos + 1, self.len)? {
                Some(p) => {
                    self.damage.resyncs += 1;
                    self.damage.skipped += p - self.pos;
                    // the packet before the junk may have been cut into: the last one handed out cannot be
                    // taken back, but the next is checked; any stream may have lost packets here
                    self.pos = p;
                    self.lost = self.keys.clone();
                }
                None => self.ended = true,
            }
            return Ok(());
        }
        let sid = d[3];
        if sid == 0xBA {
            let h = self.win.get(r, self.pos, 14)?.to_vec();
            self.pos += pack_head(&h, 0).map_or(4, |(n, _)| n as u64);
            return Ok(());
        }
        if sid == 0xB9 {
            self.pos += 4;
            return Ok(());
        }
        if d.len() < 6 {
            self.ended = true;
            return Ok(());
        }
        let n = u16::from_be_bytes([d[4], d[5]]) as usize;
        let here = self.pos;
        self.pos += 6 + n as u64;
        if !matches!(sid, 0xBD | 0xC0..=0xEF | 0xFD) {
            return Ok(());
        }
        // a quick look at the sub-stream before reading the whole packet
        let body = self.win.get(r, here, 6 + n)?.to_vec();
        let Some(h) = self.form.packet_head(&body) else {
            self.damage.bad_pes += 1;
            return Ok(());
        };
        let mut damaged = body.len() < 6 + n;
        if damaged {
            self.damage.bad_pes += 1;
            if self.pos >= self.len {
                self.lost = self.keys.clone();
            }
        }
        // the next start code must follow this packet: if junk follows, this packet was probably cut into
        if !damaged && self.pos + 3 <= self.len {
            let next = self.win.get(r, self.pos, 3)?;
            if next != [0, 0, 1] {
                damaged = true;
            }
        }
        let payload = &body[h.payload.min(body.len())..];
        let (key, skip, lpcm) = if sid == 0xBD {
            let Some((sub, skip)) = private1(payload) else { return Ok(()) };
            (((sid as u32) << 8) | sub as u32 | 0x1_0000, skip, if (0xA0..=0xA7).contains(&sub) { payload.get(5).copied() } else { None })
        } else {
            ((sid as u32) << 8, 0, None)
        };
        if !self.keys.contains(&key) {
            return Ok(());
        }
        let lost_before = match self.lost.iter().position(|&k| k == key) {
            Some(i) => {
                self.lost.swap_remove(i);
                true
            }
            None => false,
        };
        self.ready.push_back(Pes { key, pts: h.pts, dts: h.dts, data: payload[skip..].to_vec(), pos: here, rai: false, damaged, lost_before, lpcm, holes: Vec::new(), incomplete: false });
        Ok(())
    }
}

// ---- video access units ---------------------------------------------------------------------------------------

/// A video access unit (Annex B, as in the stream).
#[derive(Clone, Debug, Default)]
pub struct Au {
    pub data: Vec<u8>,
    /// 33-bit time stamps of the PES packet the access unit starts in (None when it carries none or another
    /// access unit took them).
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub pos: u64,
    pub rai: bool,
    /// The video's own keyframe test: an IDR picture (H.264), an IRAP picture (HEVC), an I picture (MPEG-2).
    pub key: bool,
    pub damaged: bool,
    /// Where in `data` octets were lost (transport stream packets missing); empty when nothing was, or when a damaged
    /// access unit lost data at an unknown place.
    pub holes: Vec<usize>,
    /// Its PES packet was marked as a picture that lost data before it was written (Pes::incomplete).
    pub incomplete: bool,
}

#[derive(Clone, Copy, Debug)]
struct Mark {
    at: usize,
    pts: Option<i64>,
    dts: Option<i64>,
    pos: u64,
    rai: bool,
    damaged: bool,
    lost_before: bool,
    incomplete: bool,
}

/// Cuts an Annex B stream (or an MPEG-2 video stream) into access units.
pub struct Aus {
    hevc: bool,
    /// MPEG-2 video: start codes, not NAL units; `field` is the parity of a first field whose second has not come.
    mpeg2: bool,
    field: Option<u8>,
    buf: Vec<u8>,
    marks: VecDeque<Mark>,
    /// The current access unit's first start code in `buf`, where scanning for the next goes on, and what the
    /// current one holds so far.
    start: Option<usize>,
    scan: usize,
    vcl: bool,
    key: bool,
    /// The PES packet the current access unit starts in.
    containing: Option<Mark>,
    /// Where in `buf` data was lost (the PES packets' holes).
    holes: VecDeque<usize>,
}

impl Aus {
    pub fn new(hevc: bool) -> Aus {
        Aus { hevc, mpeg2: false, field: None, buf: Vec::new(), marks: VecDeque::new(), start: None, scan: 0, vcl: false, key: false, containing: None, holes: VecDeque::new() }
    }

    pub fn new_mpeg2() -> Aus {
        Aus { mpeg2: true, ..Aus::new(false) }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.marks.clear();
        self.start = None;
        self.scan = 0;
        self.vcl = false;
        self.key = false;
        self.containing = None;
        self.field = None;
        self.holes.clear();
    }

    pub fn push(&mut self, p: &Pes) {
        if self.buf.len() + p.data.len() > MAX_AU {
            // no access unit ends in this much data: damage
            self.reset();
        }
        if self.holes.len() < 256 {
            self.holes.extend(p.holes.iter().map(|&h| self.buf.len() + h));
        }
        self.marks.push_back(Mark { at: self.buf.len(), pts: p.pts, dts: p.dts, pos: p.pos, rai: p.rai, damaged: p.damaged, lost_before: p.lost_before, incomplete: p.incomplete });
        self.buf.extend_from_slice(&p.data);
    }

    /// Whether the NAL unit whose header starts at `h` begins a new access unit, and what it is (VCL, key).
    fn nal(&mut self, h: usize) -> Option<(bool, bool, bool)> {
        let b = &self.buf;
        if self.mpeg2 {
            // h: the start code value. A picture's slices are its VCL data; a sequence header, a group of pictures
            // header or a picture start code after them begins the next access unit, except the second field of a
            // pair (its parity from the first field's picture coding extension)
            let (code, b1, b3) = (*b.get(h)?, *b.get(h + 1)?, *b.get(h + 3)?);
            return Some(match code {
                0x01..=0xAF => (false, true, false),
                0xB3 | 0xB8 => {
                    // a pair left without its second field ends here too
                    self.field = None;
                    (self.vcl, false, false)
                }
                0x00 => {
                    let key = (*b.get(h + 2)? >> 3) & 7 == 1;
                    (self.vcl && self.field.is_none(), false, key)
                }
                0xB5 if b1 >> 4 == 8 => {
                    let structure = b3 & 3;
                    self.field = match (structure, self.field) {
                        (3, _) => None,
                        (s, Some(f)) if s != f => None,
                        (s, _) => Some(s),
                    };
                    (false, false, false)
                }
                _ => (false, false, false),
            });
        }
        if self.hevc {
            let (b0, b1, b2) = (*b.get(h)?, *b.get(h + 1)?, *b.get(h + 2)?);
            let t = (b0 >> 1) & 0x3F;
            let layer = ((b0 & 1) << 5) | (b1 >> 3);
            if t < 32 {
                let first = b2 & 0x80 != 0;
                return Some((self.vcl && first && layer == 0, true, (16..=23).contains(&t)));
            }
            let starts = layer == 0 && matches!(t, 32..=35 | 39 | 41..=44 | 48..=55);
            Some((self.vcl && starts, false, false))
        } else {
            let (b0, b1) = (*b.get(h)?, *b.get(h + 1)?);
            let t = b0 & 0x1F;
            if t == 1 || t == 5 {
                // first_mb_in_slice = 0 codes as a single 1 bit
                return Some((self.vcl && b1 & 0x80 != 0, true, t == 5));
            }
            let starts = matches!(t, 6..=9 | 14..=18);
            Some((self.vcl && starts, false, false))
        }
    }

    /// The next complete access unit (`end`: the stream has ended, the last one is complete as it is).
    pub fn take(&mut self, end: bool) -> Option<Au> {
        let need = if self.mpeg2 { 4 } else if self.hevc { 3 } else { 2 };
        loop {
            let b = &self.buf;
            let mut i = self.scan;
            let mut found = None;
            while i + 3 + need <= b.len() {
                if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            let Some(sc) = found else {
                self.scan = i.max(self.scan);
                if end {
                    let n = self.buf.len();
                    let au = self.cut(n);
                    self.start = None;
                    return au;
                }
                return None;
            };
            self.scan = sc + 3;
            let (new, vcl, key) = self.nal(sc + 3)?;
            match self.start {
                None if self.mpeg2 && !matches!(self.buf.get(sc + 3), Some(0x00 | 0xB3 | 0xB8)) => {
                    // MPEG-2 after a restart: the end of a picture (its slices) before the first header is not an
                    // access unit; dropped with the next one's start, which keeps the time stamp of the packet it
                    // is in (a seek starts at that packet)
                }
                None => {
                    self.field = None;
                    // the first access unit begins at the first start code; data before it is dropped
                    let at = if sc > 0 && self.buf[sc - 1] == 0 { sc - 1 } else { sc };
                    self.drop_before(at);
                    self.start = Some(0);
                    self.scan = sc - at + 3;
                    self.vcl = vcl;
                    self.key = key;
                }
                Some(_) if new => {
                    // the zero_byte before a 4-octet start code goes with the new access unit (in MPEG-2 the octet before
                    // may be the last slice's own: its codes can end in zeros)
                    let cut = if !self.mpeg2 && sc > 0 && self.buf[sc - 1] == 0 { sc - 1 } else { sc };
                    let au = self.cut(cut);
                    self.scan = sc - cut + 3;
                    self.vcl = vcl;
                    self.key = key;
                    if au.is_some() {
                        return au;
                    }
                }
                Some(_) => {
                    self.vcl |= vcl;
                    self.key |= key;
                }
            }
        }
    }

    /// Drops the octets before `at` (their packets' marks move to where the access unit starts).
    fn drop_before(&mut self, at: usize) {
        self.buf.drain(..at);
        for m in &mut self.marks {
            m.at = m.at.saturating_sub(at);
        }
        self.holes.retain(|&h| h >= at);
        for h in &mut self.holes {
            *h -= at;
        }
    }

    /// The current access unit, ending at `end` in `buf`.
    fn cut(&mut self, end: usize) -> Option<Au> {
        self.start?;
        if end == 0 {
            return None;
        }
        // the packet the access unit starts in: the last that started at or before its first start code (its
        // zero_byte may come first); its time stamps are this access unit's unless an earlier one took them
        let first = if self.buf.starts_with(&[0, 0, 0, 1]) { 1 } else { 0 };
        let mut taken = None;
        while let Some(m) = self.marks.front() {
            if m.at <= first {
                taken = Some(*m);
                self.marks.pop_front();
            } else {
                break;
            }
        }
        if taken.is_some() {
            self.containing = taken;
        }
        let c = self.containing;
        let damaged = c.is_some_and(|m| m.damaged) || self.marks.iter().any(|m| (m.at < end && m.damaged) || (m.at <= end && m.lost_before));
        let data: Vec<u8> = self.buf.drain(..end).collect();
        // packets that started inside this access unit: the last one is where the next starts (kept at 0)
        for m in &mut self.marks {
            m.at = m.at.saturating_sub(end);
        }
        // a hole at the very end goes with this access unit (its last NAL unit may be cut short)
        let mut holes = Vec::new();
        while let Some(&h) = self.holes.front() {
            if h > end {
                break;
            }
            holes.push(h);
            self.holes.pop_front();
        }
        for h in &mut self.holes {
            *h -= end;
        }
        let (pts, dts) = taken.map_or((None, None), |m| (m.pts, m.dts));
        Some(Au { data, pts, dts, pos: c.map_or(0, |m| m.pos), rai: c.is_some_and(|m| m.rai), key: self.key, damaged: damaged || !holes.is_empty(), holes, incomplete: c.is_some_and(|m| m.incomplete) })
    }
}

// ---- sound frames ---------------------------------------------------------------------------------------------

/// A sound frame (or AC-3/E-AC-3/DTS access unit), as the decoder takes it.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub data: Vec<u8>,
    pub pts: Option<i64>,
    pub pos: u64,
    /// Samples per channel (0 for LPCM blocks, counted from the data).
    pub samples: u32,
    pub rate: u32,
    pub damaged: bool,
}

/// Cuts a sound elementary stream into frames by their sync words.
pub struct Frames {
    pub es: Es,
    buf: Vec<u8>,
    marks: VecDeque<Mark>,
    containing: Option<Mark>,
    /// A frame was found where the previous one ended (no search needed).
    locked: bool,
    pub lpcm: Option<Lpcm>,
    /// Every LPCM packet so far held whole groups (so a packet start is a group start).
    lpcm_whole: bool,
    /// The LPCM group boundary is to be found again (after a loss or a seek).
    realign: bool,
    /// MPEG audio: the stream's layer (0: any).
    pub layer: u8,
}

/// The frame at the start of `d`: its length, samples and rate; None when no frame starts there.
fn frame_at(es: Es, layer: u8, d: &[u8]) -> Option<(usize, u32, u32, bool)> {
    match es {
        Es::Adts => crate::sound::mpa::adts_header(d).map(|h| (h.size, 1024 * h.blocks as u32, h.rate, true)),
        // MPEG audio: frames of the stream's layer (any, when it is not known)
        Es::Mpa => crate::sound::mpa::mpa_header(d).filter(|h| layer == 0 || h.layer == layer).map(|h| (h.size, h.samples, h.rate, true)),
        Es::Ac3 | Es::Eac3 => crate::sound::ac3::sync(d).map(|s| (s.size, 256 * s.blocks as u32, s.rate, s.starts_unit())),
        Es::Dts => match crate::sound::dts::sync(d) {
            Some(s) => Some((s.file_len, s.samples, s.rate, true)),
            None => crate::sound::dts::ext_len(d).map(|n| (n, 0, 0, false)),
        },
        // Blu-ray LPCM: one frame a packet, its header giving its length
        Es::BdLpcm => BdLpcm::parse(d).map(|h| (4 + h.payload, h.samples(), h.rate, true)),
        Es::Opus | Es::Ulaw | Es::Alaw => control_frame(d).map(|(head, n)| {
            let body = &d[head.min(d.len())..(head + n).min(d.len())];
            if es == Es::Opus {
                (head + n, crate::sound::opus::Decoder::packet_samples(body) as u32, 48_000, true)
            } else {
                (head + n, n as u32, 8_000, true)
            }
        }),
        _ => None,
    }
}

/// An opus_control_header at the start of `d` (ETSI TS 102 366 annex: the 11-bit prefix 0x3FF, trim and extension
/// flags, au_size as 0xFF octets and a last one, then the trims and the extension): (its length, the packet's).
pub fn control_frame(d: &[u8]) -> Option<(usize, usize)> {
    if d.len() < 3 || d[0] != 0x7F || d[1] & 0xE0 != 0xE0 {
        return None;
    }
    let flags = d[1];
    let mut i = 2;
    let mut n = 0usize;
    loop {
        let b = *d.get(i)?;
        i += 1;
        n += b as usize;
        if b != 0xFF {
            break;
        }
        if n > 1 << 20 {
            return None;
        }
    }
    if flags & 0x10 != 0 {
        i += 2;
    }
    if flags & 0x08 != 0 {
        i += 2;
    }
    if flags & 0x04 != 0 {
        i += 1 + *d.get(i)? as usize;
    }
    (n > 0).then_some((i, n))
}

impl Frames {
    pub fn new(es: Es, lpcm: Option<Lpcm>) -> Frames {
        Frames { es, buf: Vec::new(), marks: VecDeque::new(), containing: None, locked: false, lpcm, lpcm_whole: true, realign: false, layer: 0 }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.marks.clear();
        self.containing = None;
        self.locked = false;
        // after a seek the first packet may start inside a group
        self.realign = self.lpcm.is_some();
    }

    pub fn push(&mut self, p: &Pes) {
        if self.buf.len() + p.data.len() > MAX_AU {
            self.reset();
        }
        if p.damaged {
            // a frame cannot be trusted across lost data: the sync is searched for again after it
            self.locked = false;
        }
        if let (Some(b), Es::DvdLpcm) = (p.lpcm, self.es) {
            if let Some(l) = Lpcm::parse(b) {
                self.lpcm = Some(l);
                self.lpcm_whole &= p.data.len().is_multiple_of(l.group());
            }
        }
        self.marks.push_back(Mark { at: self.buf.len(), pts: p.pts, dts: p.dts, pos: p.pos, rai: p.rai, damaged: p.damaged, lost_before: p.lost_before, incomplete: p.incomplete });
        self.buf.extend_from_slice(&p.data);
    }

    /// The marks of packets that started at or before the frame starting at 0: the last is the one the frame
    /// starts in, and its time stamp is the frame's unless an earlier frame took it.
    fn take_marks(&mut self) -> Option<Mark> {
        let mut taken = None;
        while let Some(m) = self.marks.front() {
            if m.at == 0 {
                taken = Some(*m);
                self.marks.pop_front();
            } else {
                break;
            }
        }
        if taken.is_some() {
            self.containing = taken;
        }
        taken
    }

    /// Drops `n` octets from the front (marks inside them move to 0).
    fn drain(&mut self, n: usize) {
        self.buf.drain(..n);
        for m in &mut self.marks {
            m.at = m.at.saturating_sub(n);
        }
    }

    /// The next whole frame (`end`: no more data is coming).
    pub fn take(&mut self, end: bool) -> Option<Frame> {
        if self.es == Es::DvdLpcm {
            return self.take_lpcm(end);
        }
        // a frame start: one that the next frame follows (or the data ends after); right where the previous
        // frame ended (`locked`), a frame is taken without that check
        let mut i = 0;
        let mut got = None;
        while i + 16 <= self.buf.len() || (end && i + 7 <= self.buf.len()) {
            let Some((n, samples, rate, starts)) = frame_at(self.es, self.layer, &self.buf[i..]).filter(|f| f.0 > 0 && f.3) else {
                i += 1;
                continue;
            };
            let _ = starts;
            // the frames that belong to this one (E-AC-3 dependent substreams, a DTS-HD extension)
            let mut len = n;
            let follows = loop {
                if i + len + 16 > self.buf.len() && !end {
                    break None;
                }
                match self.buf.get(i + len..).and_then(|d| frame_at(self.es, self.layer, d)) {
                    Some((m, _, _, false)) if m > 0 => len += m,
                    Some(_) => break Some(true),
                    None => break Some(i + len >= self.buf.len()),
                }
            };
            match follows {
                Some(true) => {}
                // not followed by a frame: a false sync, unless the previous frame ended here
                Some(false) if !(self.locked && i == 0) => {
                    i += 1;
                    continue;
                }
                Some(false) => {}
                // more data is needed to tell
                None => return None,
            }
            if i + len > self.buf.len() {
                if end {
                    i += 1;
                    continue;
                }
                return None;
            }
            got = Some((i, len, samples, rate));
            break;
        }
        let Some((at, len, samples, rate)) = got else {
            // keep the last octets: a frame start may straddle the next packet
            if end {
                self.reset();
            } else {
                let n = self.buf.len().saturating_sub(16);
                if n > 0 {
                    self.locked = false;
                    self.drain(n);
                }
            }
            return None;
        };
        if at > 0 {
            self.locked = false;
            self.drain(at);
        }
        let stamped = self.take_marks();
        let damaged = self.containing.is_some_and(|m| m.damaged) || self.marks.iter().any(|m| m.at < len && (m.damaged || (m.lost_before && m.at > 0)));
        if let Some(cut) = self.whole_packet_inside(damaged, len) {
            let data: Vec<u8> = self.buf[..cut].to_vec();
            self.drain(cut);
            self.locked = false;
            return Some(Frame { data, pts: None, pos: self.containing.map_or(0, |m| m.pos), samples, rate, damaged: true });
        }
        let data: Vec<u8> = self.buf[..len].to_vec();
        self.drain(len);
        self.locked = true;
        Some(Frame { data, pts: stamped.and_then(|m| m.pts), pos: self.containing.map_or(0, |m| m.pos), samples, rate, damaged })
    }

    /// A damaged frame of `len` octets that runs into a later packet with no damage: where that packet starts
    /// (the damage ends there, and the packet's time stamp belongs to the frame that starts in it).
    fn whole_packet_inside(&self, damaged: bool, len: usize) -> Option<usize> {
        if !damaged {
            return None;
        }
        self.marks.iter().find(|m| m.at > 0 && m.at < len && !m.damaged).map(|m| m.at)
    }

    /// DVD LPCM: the whole groups of samples in hand, with the time stamp of the packet they start in.
    fn take_lpcm(&mut self, end: bool) -> Option<Frame> {
        let l = self.lpcm?;
        let g = l.group();
        // a packet after lost data starts here: the groups are to be found again from it
        for m in self.marks.iter_mut().take_while(|m| m.at == 0) {
            if m.lost_before {
                m.lost_before = false;
                self.realign = true;
            }
        }
        if self.realign {
            // what is in hand before the next packet start belongs to the damaged (or an earlier) packet
            match self.marks.front().map(|m| m.at) {
                Some(0) => {}
                Some(at) => return Some(self.skip_lpcm(at, &l)),
                None if self.buf.is_empty() => return None,
                None => {
                    let n = self.buf.len();
                    return Some(self.skip_lpcm(n, &l));
                }
            }
            if self.lpcm_whole {
                // packets hold whole groups: a packet start is a group start
                self.realign = false;
            } else {
                if self.buf.len() < 64 * g && !end {
                    return None;
                }
                // the samples show where a unit starts; the packet starts on a sample (FFmpeg's do), and the
                // one offset that is both a unit and a sample boundary is the group's
                let found = lpcm_phase(&l, &self.buf).map(|p| {
                    let sample = 3 * l.channels as usize;
                    (p..g).step_by(12).find(|o| o % sample == 0).unwrap_or(p)
                });
                match found {
                    Some(p) => {
                        self.drain(p);
                        self.realign = false;
                    }
                    None => {
                        // not clear yet (silence): what is in hand is skipped
                        let n = self.buf.len() / g * g;
                        if n == 0 {
                            if end {
                                self.reset();
                            }
                            return None;
                        }
                        return Some(self.skip_lpcm(n, &l));
                    }
                }
            }
        }
        let n = self.buf.len() / g * g;
        if n == 0 {
            if end {
                self.reset();
            }
            return None;
        }
        let stamped = self.take_marks();
        let damaged = self.containing.is_some_and(|m| m.damaged) || self.marks.iter().any(|m| m.at < n && (m.damaged || (m.lost_before && m.at > 0)));
        if let Some(cut) = self.whole_packet_inside(damaged, n) {
            // the samples start again with the undamaged packet
            self.realign = true;
            let data: Vec<u8> = self.buf[..cut].to_vec();
            self.drain(cut);
            return Some(Frame { data, pts: None, pos: self.containing.map_or(0, |m| m.pos), samples: 0, rate: l.rate, damaged: true });
        }
        self.realign = damaged;
        let data: Vec<u8> = self.buf[..n].to_vec();
        self.drain(n);
        let samples = (n / g * l.group_samples()) as u32;
        Some(Frame { data, pts: stamped.and_then(|m| m.pts), pos: self.containing.map_or(0, |m| m.pos), samples, rate: l.rate, damaged })
    }

    /// `n` octets skipped while the LPCM groups are found again (handed out as a damaged frame).
    fn skip_lpcm(&mut self, n: usize, l: &Lpcm) -> Frame {
        self.take_marks();
        let data: Vec<u8> = self.buf[..n].to_vec();
        self.drain(n);
        Frame { data, pts: None, pos: self.containing.map_or(0, |m| m.pos), samples: 0, rate: l.rate, damaged: true }
    }
}

/// Where the first whole 24-bit LPCM unit (12 octets) starts in `d`: the offset whose high words change least
/// from one sample of a channel to the next, when it is clearly the least (a quarter of the next best or less);
/// None when it is not (silence), or for other forms. With more than two channels a group holds several units:
/// which one starts it the samples cannot show.
pub fn lpcm_phase(l: &Lpcm, d: &[u8]) -> Option<usize> {
    if l.bits != 24 {
        return None;
    }
    let ch = l.channels as usize;
    let mut cost = [u64::MAX; 12];
    let mut plain = Vec::new();
    for (p, c) in cost.iter_mut().enumerate() {
        let units = (d.len().saturating_sub(p) / 12).min(64 * ch);
        let groups = units * 12 / l.group();
        if groups < 8 {
            return None;
        }
        plain.clear();
        lpcm_plain(l, &d[p..p + groups * l.group()], &mut plain);
        let hi: Vec<i64> = plain.as_chunks::<3>().0.iter().map(|v| i16::from_be_bytes([v[0], v[1]]) as i64).collect();
        *c = hi.windows(ch + 1).map(|w| (w[ch] - w[0]).unsigned_abs()).sum::<u64>() / hi.len() as u64;
    }
    let mut order: Vec<usize> = (0..12).collect();
    order.sort_by_key(|&p| cost[p]);
    let (best, next) = (cost[order[0]], cost[order[1]]);
    (next > 0 && best.saturating_mul(4) <= next).then_some(order[0])
}

/// DVD LPCM samples (big-endian; 24 bits in units of four sample values in channel order: the high 16 bits of
/// each, then the low 8 bits of each) to plain big-endian samples of `bits / 8` octets, channel-interleaved.
pub fn lpcm_plain(l: &Lpcm, d: &[u8], out: &mut Vec<u8>) {
    match l.bits {
        24 => {
            for unit in d.as_chunks::<12>().0 {
                let (hi, lo) = unit.split_at(8);
                for v in 0..4 {
                    out.extend_from_slice(&[hi[2 * v], hi[2 * v + 1], lo[v]]);
                }
            }
        }
        _ => out.extend_from_slice(&d[..d.len() / 2 * 2]),
    }
}

// ---- tracks ---------------------------------------------------------------------------------------------------

/// Places a stream's time stamps on one line: unwrapped against the last one, a jump of more than `JUMP`
/// (a new time base) counted on from the last.
#[derive(Clone, Copy, Debug, Default)]
pub struct Line {
    last: Option<i64>,
    offset: i64,
    pub jumps: u64,
}

impl Line {
    pub fn reset(&mut self, near: i64) {
        self.last = Some(near);
        self.offset = 0;
    }
    /// The unwrapped time of `raw`; `step`: the expected step from the last one (for counting on across a jump).
    pub fn place(&mut self, raw: i64, step: i64) -> i64 {
        let near = self.last.map_or(raw, |l| l - self.offset);
        let v = unwrap(raw, near);
        if let Some(l) = self.last {
            let t = v + self.offset;
            if (t - l).abs() > JUMP {
                self.jumps += 1;
                self.offset = l + step - v;
            }
        }
        let t = v + self.offset;
        self.last = Some(t);
        t
    }
}

/// The nal_unit_type of an H.265 access unit's first VCL NAL unit (Annex B).
fn first_vcl_type(d: &[u8]) -> Option<u8> {
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            let t = (d[i + 3] >> 1) & 0x3F;
            if t < 32 {
                return Some(t);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    None
}

/// The video track of an MPEG file: access units in decoding order, seeking to keyframes.
pub struct VideoTrack {
    pub stream: Stream,
    pes: PesReader,
    aus: Aus,
    pub t0: i64,
    pub end: i64,
    line: Line,
    need_key: bool,
    /// The largest presentation time handed out since the last keyframe (for a keyframe without a PTS).
    max_pts: Option<i64>,
    last_tag: i64,
    /// Access units skipped for damage, and skipped while waiting for a keyframe after damage.
    pub damaged: u64,
    pub waited: u64,
    eos: bool,
    program: u16,
    first: u64,
    len: u64,
    time_span: (i64, i64),
    /// The playback check's control (flags::TEST_MPEG_DTS): decoding times handed out for presentation times.
    pub decode_times: bool,
    /// Access units read ahead (the leading pictures after an HEVC keyframe without a PTS).
    ahead: VecDeque<Au>,
    /// The RASL pictures after the keyframe decoding starts at are being dropped (HEVC).
    drop_rasl: bool,
    /// A live stream that loses data (H.264 and HEVC): once a keyframe has started decoding, a damaged access unit
    /// is handed on with the NAL units data was lost from taken out (`conceal_nals`), and one with nothing left (or
    /// lost at an unknown place) is left out, instead of everything waiting for the next keyframe; the player
    /// conceals what is missing.
    pub conceal: bool,
    /// Damaged access units handed on with what was left of them.
    pub concealed: u64,
    /// The access unit handed out last lost data (on the network before it was written, or in this stream): the
    /// player conceals what is missing.
    pub last_damaged: bool,
    /// Where seeks start looking: (time, unwrapped like the PTS, file offset) pairs in time order, a DVD title's time
    /// map; empty: the whole file is bisected.
    pub index: Vec<(i64, u64)>,
}

/// An access unit's NAL units with every one that data was lost from (a hole at `holes`) taken out: from the last
/// start code wholly before a hole to the first one at or after it (a start code made across a hole is not one).
/// None when no VCL NAL unit is left (`vcl`: whether a NAL unit's first header octet is a slice's).
pub fn conceal_nals(data: &[u8], holes: &[usize], vcl: impl Fn(u8) -> bool) -> Option<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    // the spans taken out
    let mut cut: Vec<(usize, usize)> = Vec::new();
    for &h in holes {
        let from = starts.iter().rev().find(|&&s| s + 3 <= h).copied().unwrap_or(0);
        let to = starts.iter().find(|&&s| s >= h).copied().unwrap_or(data.len());
        cut.push((from, to));
    }
    let gone = |s: usize| cut.iter().any(|&(a, b)| s >= a && s < b);
    let mut out = Vec::with_capacity(data.len());
    let mut any_vcl = false;
    for (k, &s) in starts.iter().enumerate() {
        if gone(s) {
            continue;
        }
        let end = starts.get(k + 1).copied().unwrap_or(data.len());
        let end = cut.iter().filter(|&&(a, _)| a > s && a < end).map(|&(a, _)| a).min().unwrap_or(end);
        if data.get(s + 3).is_some_and(|&b| vcl(b)) {
            any_vcl = true;
        }
        out.extend_from_slice(&data[s..end]);
    }
    any_vcl.then_some(out)
}

/// An access unit handed out: presentation time in ticks from the program's start; `exact` when it came with its
/// own PTS (else estimated: the player places it by its picture order).
#[derive(Clone, Debug, Default)]
pub struct VideoAu {
    pub au: Au,
    pub pts: i64,
    pub exact: bool,
}

impl VideoTrack {
    pub fn open(m: &Mpeg, si: usize) -> VideoTrack {
        let s = m.streams[si].clone();
        let (t0, end) = m.span(&s);
        let pes = PesReader::new(m, &[&s]);
        let hevc = s.es == Es::Hevc;
        let aus = if s.es == Es::Mpeg2Video { Aus::new_mpeg2() } else { Aus::new(hevc) };
        let mut line = Line::default();
        line.reset(s.first.unwrap_or(t0));
        VideoTrack { program: s.program, stream: s, pes, aus, t0, end, line, need_key: true, max_pts: None, last_tag: 0, damaged: 0, waited: 0, eos: false, first: m.first, len: m.len, time_span: (t0, end), decode_times: false, ahead: VecDeque::new(), drop_rasl: false, conceal: false, concealed: 0, last_damaged: false, index: Vec::new() }
    }

    pub fn damage(&self) -> Damage {
        self.pes.damage
    }

    /// Reads on from the first picture, keyframe or not (a piece that goes on from the one before it).
    pub fn go_on(&mut self) {
        self.need_key = false;
    }

    /// The program's start (ticks, unwrapped): the time the track's times count from.
    pub fn origin(&self) -> i64 {
        self.t0
    }

    fn time_at(&self, pos: u64) -> i64 {
        let span = (self.len - self.first).max(1) as f64;
        self.time_span.0 + (((pos.saturating_sub(self.first)) as f64 / span) * (self.time_span.1 - self.time_span.0) as f64) as i64
    }

    fn raw_next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<Au>> {
        if let Some(a) = self.ahead.pop_front() {
            return Ok(Some(a));
        }
        self.pull(r)
    }

    fn pull<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<Au>> {
        loop {
            if let Some(a) = self.aus.take(self.eos) {
                return Ok(Some(a));
            }
            if self.eos {
                return Ok(None);
            }
            match self.pes.next(r)? {
                Some(p) => self.aus.push(&p),
                None => self.eos = true,
            }
        }
    }

    /// The next access unit to decode (damaged ones skipped, then everything up to the next keyframe; with `conceal`,
    /// after the first keyframe, damaged ones handed on with what is left of them).
    pub fn next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<VideoAu>> {
        let period = self.stream.period.max(1);
        let hevc = self.stream.es == Es::Hevc;
        let nal_codec = matches!(self.stream.es, Es::H264 | Es::Hevc);
        loop {
            let Some(mut au) = self.raw_next(r)? else { return Ok(None) };
            if au.damaged {
                self.damaged += 1;
                if !(self.conceal && nal_codec && !self.need_key) {
                    self.need_key = true;
                    continue;
                }
                let vcl = |b: u8| if hevc { (b >> 1) & 0x3F < 32 } else { matches!(b & 0x1F, 1 | 5) };
                match conceal_nals(&au.data, &au.holes, vcl) {
                    Some(d) if !au.holes.is_empty() => {
                        au.data = d;
                        self.concealed += 1;
                    }
                    // lost at an unknown place, or no picture data left: this one is left out (the pictures after
                    // it are decoded against the nearest picture there is)
                    _ => continue,
                }
            }
            if self.need_key && !au.key {
                self.waited += 1;
                continue;
            }
            if self.need_key {
                self.drop_rasl = self.stream.es == Es::Hevc;
            }
            self.need_key = false;
            if self.drop_rasl && !au.key {
                // decoding starts at this keyframe: its RASL pictures (8, 9) cannot be decoded; RADL (6, 7) can
                match first_vcl_type(&au.data) {
                    Some(8 | 9) => {
                        self.waited += 1;
                        continue;
                    }
                    Some(6 | 7) => {}
                    _ => self.drop_rasl = false,
                }
            }
            let stamp = if self.decode_times { au.dts.or(au.pts) } else { au.pts };
            let (pts, exact) = match stamp {
                Some(raw) => (self.line.place(raw, period) - self.t0, true),
                None => {
                    // a keyframe without a PTS shows after every picture before it and after its leading
                    // pictures; others are placed by the player from their picture order
                    let t = if au.key {
                        let (n, latest) = self.leading(r)?;
                        let t = self.max_pts.unwrap_or(self.last_tag) + (1 + n) * period;
                        latest.map_or(t, |l| t.max(l + period))
                    } else {
                        self.last_tag + period
                    };
                    (t, false)
                }
            };
            if au.key {
                self.max_pts = None;
            }
            self.max_pts = Some(self.max_pts.map_or(pts, |m| m.max(pts)));
            self.last_tag = pts;
            self.last_damaged = au.damaged || au.incomplete;
            return Ok(Some(VideoAu { au, pts, exact }));
        }
    }

    /// The leading pictures (H.265 RASL and RADL, nal_unit_type 6 to 9) that follow a keyframe in decoding order,
    /// read ahead and kept: how many, and the latest presentation time among those that carry one.
    fn leading<R: Read + Seek>(&mut self, r: &mut R) -> Result<(i64, Option<i64>)> {
        if self.stream.es != Es::Hevc {
            return Ok((0, None));
        }
        let period = self.stream.period.max(1);
        let (mut n, mut latest, mut line) = (0, None, self.line);
        for i in 0..64 {
            if i == self.ahead.len() {
                match self.pull(r)? {
                    Some(a) => self.ahead.push_back(a),
                    None => break,
                }
            }
            let a = &self.ahead[i];
            if !matches!(first_vcl_type(&a.data), Some(6..=9)) {
                break;
            }
            n += 1;
            if let Some(raw) = a.pts {
                let t = line.place(raw, period) - self.t0;
                latest = Some(latest.map_or(t, |l: i64| l.max(t)));
            }
        }
        Ok((n, latest))
    }

    /// The first time stamp of this stream at or after `pos` (reading at most `PROBE_SPAN`): (its PES packet's
    /// position, unwrapped time).
    fn probe<R: Read + Seek>(&mut self, r: &mut R, pos: u64) -> Result<Option<(u64, i64)>> {
        self.pes.restart(pos);
        self.pes.limit = (pos + PROBE_SPAN).min(self.len);
        let near = self.time_at(pos);
        while let Some(p) = self.pes.next(r)? {
            if let Some(raw) = p.pts {
                return Ok(Some((p.pos, unwrap(raw, near))));
            }
        }
        Ok(None)
    }

    /// Positions the track at the last keyframe at or before `t` (ticks from the program's start; the first
    /// keyframe when there is none before); returns that keyframe's time.
    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, t: i64) -> Result<Option<i64>> {
        let target = self.t0 + t.max(0);
        // bisection: the last position whose first time stamp is at or before the target (between the index's
        // entries around it when there is an index)
        let (mut lo, mut hi) = (self.first, self.len);
        if !self.index.is_empty() {
            let k = self.index.partition_point(|e| e.0 <= target);
            if k > 0 {
                lo = self.index[k - 1].1.clamp(self.first, self.len);
            }
            if let Some(e) = self.index.get(k + 1) {
                hi = e.1.clamp(lo, self.len);
            }
        }
        while hi - lo > BISECT_SPAN {
            let mid = lo + (hi - lo) / 2;
            match self.probe(r, mid)? {
                Some((_, v)) if v <= target => lo = mid,
                _ => hi = mid,
            }
        }
        // read forward from before it to the keyframe at or before the target: further back each time none is
        // found
        let mut back = 2 * BISECT_SPAN;
        loop {
            let from = lo.saturating_sub(back).max(self.first);
            let found = self.window(r, from, target)?;
            if let Some((pos, time)) = found {
                self.restart_at(pos, time);
                return Ok(Some(time - self.t0));
            }
            if from == self.first {
                // no keyframe at or before the target: the first one
                return match self.window(r, self.first, i64::MAX)? {
                    Some((pos, time)) => {
                        self.restart_at(pos, time);
                        Ok(Some(time - self.t0))
                    }
                    None => Ok(None),
                };
            }
            back *= 4;
        }
    }

    /// From `from`, the last keyframe at or before `target` before the next keyframe after it: (its position,
    /// time).
    fn window<R: Read + Seek>(&mut self, r: &mut R, from: u64, target: i64) -> Result<Option<(u64, i64)>> {
        self.pes.restart(from);
        self.aus.reset();
        self.ahead.clear();
        self.eos = false;
        let mut line = Line::default();
        line.reset(self.time_at(from));
        let period = self.stream.period.max(1);
        let mut best = None;
        while let Some(au) = self.raw_next(r)? {
            let Some(raw) = au.pts else { continue };
            let time = line.place(raw, period);
            if au.key && !au.damaged {
                if time <= target {
                    best = Some((au.pos, time));
                } else if best.is_some() || target == i64::MAX {
                    break;
                } else {
                    // the first keyframe here is past the target: look further back
                    return Ok(None);
                }
                if target == i64::MAX {
                    break;
                }
            }
        }
        Ok(best)
    }

    fn restart_at(&mut self, pos: u64, time: i64) {
        self.pes.restart(pos);
        self.aus.reset();
        self.ahead.clear();
        self.eos = false;
        self.need_key = true;
        self.line.reset(time);
        self.max_pts = None;
        self.last_tag = time - self.t0;
    }

    /// Back to the start of the file.
    pub fn rewind(&mut self) {
        let t = self.stream.first.unwrap_or(self.t0);
        self.restart_at(self.first, t);
    }

    pub fn program(&self) -> u16 {
        self.program
    }
}

/// A sound track of an MPEG file: frames with their sample positions.
pub struct SoundTrack {
    pub stream: Stream,
    pes: PesReader,
    pub frames: Frames,
    pub t0: i64,
    line: Line,
    eos: bool,
    first: u64,
    len: u64,
    span: (i64, i64),
    /// Samples a frame (for a frame without a PTS: after the previous one) and the rate.
    pub rate: u32,
    next_pos: Option<i64>,
    pub damaged: u64,
}

impl SoundTrack {
    pub fn open(m: &Mpeg, si: usize) -> SoundTrack {
        let s = m.streams[si].clone();
        let (t0, end) = m.span(&s);
        let pes = PesReader::new(m, &[&s]);
        let mut line = Line::default();
        line.reset(s.first.unwrap_or(t0));
        let mut frames = Frames::new(s.es, s.lpcm);
        frames.layer = s.layer;
        SoundTrack { stream: s, pes, frames, t0, line, eos: false, first: m.first, len: m.len, span: (t0, end), rate: 0, next_pos: None, damaged: 0 }
    }

    pub fn damage(&self) -> Damage {
        self.pes.damage
    }

    fn time_at(&self, pos: u64) -> i64 {
        let span = (self.len - self.first).max(1) as f64;
        self.span.0 + (((pos.saturating_sub(self.first)) as f64 / span) * (self.span.1 - self.span.0) as f64) as i64
    }

    fn raw_next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<Frame>> {
        loop {
            if let Some(f) = self.frames.take(self.eos) {
                return Ok(Some(f));
            }
            if self.eos {
                return Ok(None);
            }
            match self.pes.next(r)? {
                Some(p) => self.frames.push(&p),
                None => self.eos = true,
            }
        }
    }

    /// The next frame and its first sample's position (samples from the program's start at the frame's rate);
    /// damaged frames are left out.
    pub fn next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<(i64, Frame)>> {
        loop {
            let Some(f) = self.raw_next(r)? else { return Ok(None) };
            if f.damaged {
                self.damaged += 1;
                self.next_pos = None;
                continue;
            }
            let rate = if f.rate > 0 { f.rate } else { self.rate.max(1) };
            self.rate = rate;
            let pos = match f.pts {
                Some(raw) => {
                    let step = f.samples as i64 * TICKS / rate as i64;
                    let t = self.line.place(raw, step) - self.t0;
                    let p = (t as i128 * rate as i128 + TICKS as i128 / 2).div_euclid(TICKS as i128) as i64;
                    // on from the previous frame when within a sample or two of it (time stamps are rounded to
                    // the 90 kHz clock); LPCM counts on through any difference short of a new time base: its
                    // samples are its time (FFmpeg's time stamps run 1 sample a packet off them, which would make a
                    // gap or an overlap at every packet)
                    let slack = if self.stream.es == Es::DvdLpcm { rate as i64 * 10 } else { 2 };
                    match self.next_pos {
                        Some(n) if (p - n).abs() <= slack => n,
                        _ => p,
                    }
                }
                None => match self.next_pos {
                    Some(n) => n,
                    None => continue,
                },
            };
            self.next_pos = Some(pos + f.samples as i64);
            return Ok(Some((pos, f)));
        }
    }

    fn probe<R: Read + Seek>(&mut self, r: &mut R, pos: u64) -> Result<Option<i64>> {
        self.pes.restart(pos);
        self.pes.limit = (pos + PROBE_SPAN).min(self.len);
        let near = self.time_at(pos);
        while let Some(p) = self.pes.next(r)? {
            if let Some(raw) = p.pts {
                return Ok(Some(unwrap(raw, near)));
            }
        }
        Ok(None)
    }

    /// Positions the track so that the next frame starts at or before `t` ticks from the program's start (the
    /// first one when `t` is before it), `back` frames earlier.
    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, t: i64, back: u32) -> Result<()> {
        let target = self.t0 + t.max(0);
        let (mut lo, mut hi) = (self.first, self.len);
        while hi - lo > BISECT_SPAN {
            let mid = lo + (hi - lo) / 2;
            match self.probe(r, mid)? {
                Some(v) if v <= target => lo = mid,
                _ => hi = mid,
            }
        }
        let mut from = lo.saturating_sub(BISECT_SPAN).max(self.first);
        loop {
            // the PES packets with a time stamp from `from` on: the last at or before the target, `back` frames
            // (packets) earlier
            self.pes.restart(from);
            let mut line = Line::default();
            line.reset(self.time_at(from));
            let mut seen: VecDeque<u64> = VecDeque::new();
            let mut before = false;
            let mut first_after = None;
            while let Some(p) = self.pes.next(r)? {
                let Some(raw) = p.pts else { continue };
                let time = line.place(raw, 0);
                if time <= target {
                    before = true;
                    seen.push_back(p.pos);
                    if seen.len() > back as usize + 1 {
                        seen.pop_front();
                    }
                } else {
                    first_after = Some(p.pos);
                    break;
                }
            }
            if before || from == self.first {
                let pos = if before { *seen.front().unwrap() } else { first_after.unwrap_or(self.first) };
                self.pes.restart(pos);
                self.frames.reset();
                self.eos = false;
                self.next_pos = None;
                self.line.reset(self.time_at(pos));
                return Ok(());
            }
            from = from.saturating_sub(4 * BISECT_SPAN).max(self.first);
        }
    }

    pub fn rewind(&mut self) {
        self.pes.restart(self.first);
        self.frames.reset();
        self.eos = false;
        self.next_pos = None;
        self.line.reset(self.stream.first.unwrap_or(self.t0));
    }
}

/// An HEVCDecoderConfigurationRecord (4-octet lengths) from VPS, SPS and PPS NAL units: the general profile,
/// tier and level copied from the SPS (its octets 3 to 14), the arrays of parameter sets. None without an SPS and
/// a PPS.
pub fn make_hvcc(vps: &[&[u8]], sps: &[&[u8]], pps: &[&[u8]]) -> Option<Vec<u8>> {
    let first = sps.first()?;
    if first.len() < 15 || pps.is_empty() {
        return None;
    }
    let mut c = vec![1];
    c.extend_from_slice(&first[3..15]);
    // min_spatial_segmentation, parallelism, chroma format, bit depths, frame rate: not given (the decoder reads
    // the SPS); lengthSizeMinusOne 3
    c.extend_from_slice(&[0xF0, 0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F]);
    let arrays: Vec<(u8, &[&[u8]])> = [(32u8, vps), (33, sps), (34, pps)].into_iter().filter(|a| !a.1.is_empty()).collect();
    c.push(arrays.len() as u8);
    for (t, nals) in arrays {
        c.push(0x80 | t);
        let n = nals.len().min(0xFFFF);
        c.extend_from_slice(&(n as u16).to_be_bytes());
        for u in nals.iter().take(n) {
            c.extend_from_slice(&(u.len().min(0xFFFF) as u16).to_be_bytes());
            c.extend_from_slice(&u[..u.len().min(0xFFFF)]);
        }
    }
    Some(c)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn subtitle_streams_by_stream_type_and_descriptor() {
        assert_eq!(ts_es(0x06, None, &[0x0A, 0x59]), Es::DvbSub);
        assert_eq!(ts_es(0x90, None, &[]), Es::Pgs);
        // private data without the subtitling descriptor stays unknown (then sniffed for sound), not subtitles
        assert_eq!(ts_es(0x06, None, &[0x0A]), Es::Other);
        assert_eq!(ts_es(0x06, Some(*b"AC-3"), &[]), Es::Ac3);
        assert_eq!([Es::DvbSub.kind(), Es::Pgs.kind(), Es::DvdSub.kind()], [Kind::Subtitle; 3]);
        assert_eq!(Es::DvbSub.name(), "dvb_subtitle");
    }

    /// A 5-octet time stamp field with prefix `p` ('0010' PTS only, '0011' PTS with DTS, '0001' DTS).
    fn ts_field(p: u8, t: i64) -> [u8; 5] {
        let t = t & (WRAP - 1);
        [(p << 4) | (((t >> 30) as u8 & 7) << 1) | 1, (t >> 22) as u8, (((t >> 15) as u8 & 0x7F) << 1) | 1, (t >> 7) as u8, ((t as u8 & 0x7F) << 1) | 1]
    }

    pub fn pes(sid: u8, pts: Option<i64>, dts: Option<i64>, data: &[u8], bounded: bool) -> Vec<u8> {
        let mut h = Vec::new();
        let flags = match (pts, dts) {
            (Some(_), Some(_)) => 0xC0,
            (Some(_), None) => 0x80,
            _ => 0,
        };
        let mut opt = Vec::new();
        if let Some(p) = pts {
            opt.extend(ts_field(if dts.is_some() { 3 } else { 2 }, p));
        }
        if let Some(d) = dts {
            opt.extend(ts_field(1, d));
        }
        h.extend([0, 0, 1, sid]);
        let n = 3 + opt.len() + data.len();
        h.extend((if bounded { n as u16 } else { 0 }).to_be_bytes());
        h.extend([0x84, flags, opt.len() as u8]);
        h.extend(opt);
        h.extend(data);
        h
    }

    fn section(table: u8, ext: u16, body: &[u8]) -> Vec<u8> {
        let n = 5 + body.len() + 4;
        let mut s = vec![table, 0xB0 | (n >> 8) as u8, n as u8];
        s.extend(ext.to_be_bytes());
        s.extend([0xC1, 0, 0]);
        s.extend(body);
        let c = crc32(&s);
        s.extend(c.to_be_bytes());
        s
    }

    /// TS packets of `pid` carrying `data` (a PES packet or a section with its pointer field), with continuity
    /// counters from `cc`; `rai` on the first.
    fn packets(pid: u16, data: &[u8], cc: &mut u8, rai: bool, out: &mut Vec<u8>) {
        let mut at = 0;
        let mut first = true;
        while at < data.len() || first {
            let room = 184 - if first && rai { 2 } else { 0 };
            let take = (data.len() - at).min(room);
            let mut p = vec![0x47, ((pid >> 8) as u8) | if first { 0x40 } else { 0 }, pid as u8];
            let stuff = room - take;
            if (first && rai) || stuff > 0 {
                let alen = if first && rai { 1 + stuff } else { stuff - 1 };
                p.push(0x30 | *cc);
                p.push(alen as u8);
                if alen > 0 {
                    p.push(if first && rai { 0x40 } else { 0 });
                    p.extend(std::iter::repeat_n(0xFF, alen - 1));
                }
            } else {
                p.push(0x10 | *cc);
            }
            p.extend(&data[at..at + take]);
            assert_eq!(p.len(), 188);
            out.extend(p);
            *cc = (*cc + 1) & 15;
            at += take;
            first = false;
        }
    }

    /// A Blu-ray LPCM frame: the 4-octet header (`assignment`, rate code, bits code), then `samples` groups of
    /// `coded` channels with the value of `value(sample, channel)` (big-endian, 2 or 3 octets).
    pub fn bd_lpcm_frame(assignment: u8, rate_code: u8, bits_code: u8, coded: usize, samples: usize, value: impl Fn(usize, usize) -> i32) -> Vec<u8> {
        let w = if bits_code == 1 { 2 } else { 3 };
        let payload = samples * coded * w;
        let mut f = (payload as u16).to_be_bytes().to_vec();
        f.extend([(assignment << 4) | rate_code, (bits_code << 6) | 0x20]);
        for s in 0..samples {
            for c in 0..coded {
                f.extend(&value(s, c).to_be_bytes()[4 - w..]);
            }
        }
        f
    }

    /// A small TS holding one Blu-ray LPCM stream (stream type 0x80 on PID 0x1100): one frame a PES packet (private
    /// stream 1), each frame's PTS after the one before (`step` ticks apart from 90000).
    pub fn bd_lpcm_file(frames: &[Vec<u8>], step: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut c0, mut c1, mut ca) = (0u8, 0u8, 0u8);
        let mut pat = vec![0u8];
        pat.extend(section(0, 1, &[0, 1, 0xF0, 0x00]));
        packets(0, &pat, &mut c0, false, &mut out);
        let mut pmt = vec![0u8];
        pmt.extend(section(2, 1, &[0xF1, 0x00, 0xF0, 0x00, 0x80, 0xF1, 0x00, 0xF0, 0x00]));
        packets(0x1000, &pmt, &mut c1, false, &mut out);
        for (k, f) in frames.iter().enumerate() {
            packets(0x1100, &pes(0xBD, Some(90000 + step * k as i64), None, f, true), &mut ca, k == 0, &mut out);
        }
        out
    }

    #[test]
    fn blu_ray_lpcm_headers_as_the_patents_describe_them() {
        // the patent's example: 48 kHz, 24 bits, 6 channels (3/2+LFE), 240 samples a frame: 4,320 octets
        let h = BdLpcm::parse(&[0x10, 0xE0, 0x91, 0xC0]).unwrap();
        assert_eq!((h.payload, h.assignment, h.rate, h.bits, h.channels(), h.mask(), h.samples()), (4320, 9, 48000, 24, 6, 0x60F, 240));
        // bd-h264's German track: 960 octets, stereo, 48 kHz, 16 bits, the start flag set
        let h = BdLpcm::parse(&[0x03, 0xC0, 0x31, 0x60]).unwrap();
        assert_eq!((h.payload, h.channels(), h.rate, h.bits, h.samples(), h.group()), (960, 2, 48000, 16, 240, 4));
        // 96 and 192 kHz, 20 bits (carried in 3 octets)
        assert_eq!(BdLpcm::parse(&[0x00, 0x30, 0x34, 0x80]).map(|h| (h.rate, h.bits, h.sample_octets())), Some((96000, 20, 3)));
        assert_eq!(BdLpcm::parse(&[0x00, 0x30, 0x35, 0xC0]).map(|h| h.rate), Some(192000));
        // padding: an odd channel count is coded as the next even one
        assert_eq!(BdLpcm::parse(&[0x00, 0x08, 0x11, 0x40]).map(|h| (h.channels(), h.group(), h.samples())), Some((1, 4, 2)));
        assert_eq!(BdLpcm::parse(&[0x00, 0x30, 0xA1, 0xC0]).map(|h| (h.channels(), h.group(), h.mask())), Some((7, 24, 0x637)));
        // reserved values and payloads that are not whole groups are no header
        for bad in [[0x03, 0xC0, 0x30, 0x60], [0x03, 0xC0, 0x32, 0x60], [0x03, 0xC0, 0x36, 0x60], [0x03, 0xC0, 0x31, 0x00], [0x03, 0xC0, 0x01, 0x60], [0x03, 0xC0, 0x21, 0x60], [0x03, 0xC0, 0xC1, 0x60], [0x03, 0xC0, 0xF1, 0x60], [0x00, 0x00, 0x31, 0x60], [0x03, 0xC1, 0x31, 0x60], [0x00, 0x0A, 0x91, 0xC0]] {
            assert_eq!(BdLpcm::parse(&bad), None, "{bad:02x?}");
        }
        assert_eq!(BdLpcm::parse(&[0x03, 0xC0, 0x31]), None);
    }

    #[test]
    fn blu_ray_lpcm_samples_come_out_in_wave_order_without_the_padding() {
        // 3/0 coded L R C X: WAVE order is L R C, the padding left out
        let f = bd_lpcm_frame(4, 1, 1, 4, 2, |s, c| (s as i32 * 16 + c as i32 + 1) * if c == 3 { 0 } else { 1 });
        let h = BdLpcm::parse(&f).unwrap();
        let mut out = Vec::new();
        h.plain(&f[4..], 0, &mut out);
        let v: Vec<i16> = out.as_chunks::<2>().0.iter().map(|c| i16::from_be_bytes(*c)).collect();
        assert_eq!(v, [1, 2, 3, 17, 18, 19]);
        // 3/4+LFE coded L R C LS Lb Rb RS LFE: WAVE order L R C LFE Lb Rb LS RS, 24 bits
        let f = bd_lpcm_frame(11, 5, 3, 8, 1, |_, c| -(c as i32 + 1) * 4096);
        let h = BdLpcm::parse(&f).unwrap();
        out.clear();
        h.plain(&f[4..], 0, &mut out);
        let v: Vec<i32> = out.as_chunks::<3>().0.iter().map(|c| i32::from_be_bytes([c[0], c[1], c[2], 0]) >> 8).collect();
        assert_eq!(v.iter().map(|x| -x / 4096 - 1).collect::<Vec<_>>(), [0, 1, 2, 7, 4, 5, 3, 6]);
        // the controls change the samples: the channels reversed, each sample's octets reversed
        let (mut rev, mut bytes) = (Vec::new(), Vec::new());
        h.plain(&f[4..], 3, &mut rev);
        h.plain(&f[4..], 5, &mut bytes);
        assert_ne!(rev, out);
        assert_ne!(bytes, out);
        assert_eq!(rev.len(), out.len());
        // 20 bits: carried in 3 octets, the 4 bits below the sample left out
        let f = bd_lpcm_frame(3, 4, 2, 2, 1, |_, c| 0x12345F + c as i32);
        out.clear();
        BdLpcm::parse(&f).unwrap().plain(&f[4..], 0, &mut out);
        assert_eq!(out, [0x12, 0x34, 0x50, 0x12, 0x34, 0x60]);
    }

    /// A small TS: PAT, a PMT for program 1 (H.264 on 0x100, ADTS on 0x101), then `n` pictures (every third an
    /// IDR, PTS 3003 apart from `start`) each followed by an ADTS frame.
    pub fn file(n: usize, start: i64) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut c0, mut c1, mut cv, mut ca) = (0u8, 0u8, 0u8, 0u8);
        let mut pat = vec![0u8];
        pat.extend(section(0, 1, &[0, 1, 0xF0, 0x00]));
        packets(0, &pat, &mut c0, false, &mut out);
        let mut pmt = vec![0u8];
        pmt.extend(section(2, 1, &[0xE1, 0x00, 0xF0, 0x00, 0x1B, 0xE1, 0x00, 0xF0, 0x00, 0x0F, 0xE1, 0x01, 0xF0, 0x06, 0x0A, 0x04, b'e', b'n', b'g', 0]));
        packets(0x1000, &pmt, &mut c1, false, &mut out);
        for k in 0..n {
            let idr = k % 3 == 0;
            let mut es = vec![0, 0, 0, 1, 0x09, 0xF0];
            if idr {
                es.extend([0, 0, 0, 1, 0x67, 66, 0, 10, 0x80, 0, 0, 1, 0x68, 0xCE]);
            }
            es.extend([0, 0, 1, if idr { 0x65 } else { 0x41 }, 0x88]);
            es.extend(std::iter::repeat_n(k as u8, 300 + 37 * k));
            let t = start + 3003 * k as i64;
            packets(0x100, &pes(0xE0, Some(t + 6006), Some(t), &es, false), &mut cv, idr, &mut out);
            // an ADTS frame: AAC LC 48 kHz stereo, 1 block, 20 octets
            let len = 20u16;
            let a = [0xFF, 0xF1, 0x4C, 0x80, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC];
            let mut f = a.to_vec();
            f.extend([k as u8; 13]);
            packets(0x101, &pes(0xC0, Some(start + 1920 * k as i64), None, &f, true), &mut ca, false, &mut out);
        }
        out
    }

    #[test]
    fn a_transport_stream_gives_its_program_streams_and_times() {
        let d = file(30, 900_000);
        let m = read_with(&mut Cursor::new(&d), true).unwrap();
        assert_eq!((m.form, m.first, m.programs.len()), (Form::Ts { size: 188, lead: 0 }, 0, 1));
        let v: Vec<(u16, Es, &str)> = m.streams.iter().map(|s| (s.pid, s.es, s.language.as_str())).collect();
        assert_eq!(v, vec![(0x100, Es::H264, ""), (0x101, Es::Adts, "eng")]);
        assert_eq!(m.streams[0].period, 3003);
        assert_eq!(m.programs[0].t0, 900_000);
        assert_eq!(m.note(), "");
        let mut r = Cursor::new(&d);
        let mut vt = VideoTrack::open(&m, 0);
        let mut got = Vec::new();
        while let Some(a) = vt.next(&mut r).unwrap() {
            got.push((a.pts, a.au.key, a.au.data.len()));
        }
        assert_eq!(got.len(), 30);
        for (k, g) in got.iter().enumerate() {
            let want_len = 6 + if k % 3 == 0 { 14 } else { 0 } + 5 + 300 + 37 * k;
            assert_eq!(*g, (6006 + 3003 * k as i64, k % 3 == 0, want_len), "picture {k}");
        }
        // seeks land on the keyframe at or before
        for (t, want) in [(0i64, 6006i64), (6006 + 3003 * 4, 6006 + 3003 * 3), (6006 + 3003 * 29, 6006 + 3003 * 27), (-5, 6006)] {
            assert_eq!(vt.seek(&mut r, t).unwrap(), Some(want), "seek {t}");
            let a = vt.next(&mut r).unwrap().unwrap();
            assert_eq!((a.pts, a.au.key), (want, true));
        }
        let mut st = SoundTrack::open(&m, 1);
        let mut n = 0;
        while let Some((pos, f)) = st.next(&mut r).unwrap() {
            assert_eq!((pos, f.data.len(), f.samples), (1024 * n, 20, 1024));
            n += 1;
        }
        assert_eq!(n, 30);
    }

    #[test]
    fn time_stamps_wrap_past_33_bits() {
        let start = WRAP - 3003 * 10;
        let d = file(30, start);
        let m = read_with(&mut Cursor::new(&d), true).unwrap();
        assert!(m.wrapped);
        assert_eq!(m.programs[0].t0, start);
        assert!(m.programs[0].end > WRAP, "{}", m.programs[0].end);
        let mut r = Cursor::new(&d);
        let mut vt = VideoTrack::open(&m, 0);
        let mut last = -1;
        while let Some(a) = vt.next(&mut r).unwrap() {
            assert!(a.pts > last, "{} after {last}", a.pts);
            last = a.pts;
        }
        assert_eq!(last, 6006 + 3003 * 29);
        assert_eq!(vt.seek(&mut r, 6006 + 3003 * 16).unwrap(), Some(6006 + 3003 * 15));
        // control: without unwrapping the times after the wrap would be 2^33 too small
        assert!(unwrap(5, WRAP - 5) == WRAP + 5 && unwrap(WRAP - 5, 5) == -5);
    }

    #[test]
    fn junk_gaps_and_damage_are_skipped_and_said() {
        let d = file(30, 900_000);
        // junk before the first packet, and the 192-octet form
        let mut j = vec![0x47u8; 3];
        j.extend((0..500).map(|k| (k * 7) as u8));
        j.extend(&d);
        let m = read_with(&mut Cursor::new(&j), true).unwrap();
        assert_eq!(m.first, 503);
        assert!(m.note().contains("503 octets of junk"), "{}", m.note());
        let mut m2 = Vec::new();
        for p in d.chunks(188) {
            m2.extend([0x12, 0x34, 0x56, 0x78]);
            m2.extend(p);
        }
        let m = read_with(&mut Cursor::new(&m2), true).unwrap();
        assert_eq!((m.form, m.container()), (Form::Ts { size: 192, lead: 4 }, "M2TS"));
        let mut vt = VideoTrack::open(&m, 0);
        let mut r = Cursor::new(&m2);
        let mut n = 0;
        while vt.next(&mut r).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 30);
        // one packet of picture 7 (a P picture of the group from 6) taken out: the gap is caught, 7 and 8 are
        // skipped (to the next keyframe, 9)
        let mut cut = Vec::new();
        let mut seen = 0;
        let mut removed = false;
        for p in d.chunks(188) {
            let pid = (((p[1] & 0x1F) as u16) << 8) | p[2] as u16;
            if pid == 0x100 && p[1] & 0x40 != 0 {
                seen += 1;
            }
            if pid == 0x100 && seen == 8 && p[1] & 0x40 == 0 && !removed {
                removed = true;
                continue;
            }
            cut.extend(p);
        }
        let m = read_with(&mut Cursor::new(&cut), true).unwrap();
        assert_eq!(m.damage.cc_errors, 1);
        assert!(m.note().contains("1 continuity counter gap"), "{}", m.note());
        let mut vt = VideoTrack::open(&m, 0);
        let mut r = Cursor::new(&cut);
        let mut times = Vec::new();
        while let Some(a) = vt.next(&mut r).unwrap() {
            times.push((a.pts - 6006) / 3003);
        }
        assert_eq!((vt.damaged, vt.waited), (1, 1));
        assert_eq!(times, (0..30).filter(|&k| k != 7 && k != 8).collect::<Vec<i64>>());
        // control: the same count on the whole file is 0
        let m = read_with(&mut Cursor::new(&d), true).unwrap();
        assert_eq!(m.damage, Damage::default());
        // cut 100 octets before the end, inside the last packet (the sound's): said; the video's last PES packet
        // has no length to show it whole, so its access unit is skipped
        assert_eq!(((d[d.len() - 187] & 0x1F) as u16) << 8 | d[d.len() - 186] as u16, 0x101);
        let c = &d[..d.len() - 100];
        let m = read_with(&mut Cursor::new(c), true).unwrap();
        assert_eq!(m.damage.cut, 88);
        assert!(m.note().contains("ends 88 octets into a packet"), "{}", m.note());
        let mut vt = VideoTrack::open(&m, 0);
        let mut r = Cursor::new(c);
        let mut n = 0;
        while vt.next(&mut r).unwrap().is_some() {
            n += 1;
        }
        assert_eq!((n, vt.damaged), (29, 1));
        // every cut of the file opens or fails, never panics
        for at in (0..d.len()).step_by(97) {
            if let Ok(m) = read_with(&mut Cursor::new(&d[..at]), true) {
                let mut r = Cursor::new(&d[..at]);
                let mut vt = VideoTrack::open(&m, 0);
                while let Ok(Some(_)) = vt.next(&mut r) {}
                let _ = vt.seek(&mut r, 9009);
            }
        }
    }

    #[test]
    fn a_program_stream_with_private_stream_1() {
        // pack header, then video PES packets and AC-3 sub-stream packets
        let pack = |out: &mut Vec<u8>| out.extend([0, 0, 1, 0xBA, 0x44, 0, 4, 0, 4, 1, 0x01, 0x89, 0xC3, 0xF8]);
        let mut out = Vec::new();
        // an AC-3 frame: 48 kHz, frmsizecod 8 (128 words = 256 octets... at 48 kHz 64 kbps: 128 octets) ...
        let sync = |k: u8| {
            let mut f = vec![0x0B, 0x77, 0, 0, 0x00, 0x40, 0x40];
            f.resize(128, k);
            f
        };
        for k in 0..12u8 {
            pack(&mut out);
            let mut es = vec![0, 0, 0, 1, 0x09, 0xF0];
            if k % 4 == 0 {
                es.extend([0, 0, 0, 1, 0x67, 66, 0, 10, 0x80, 0, 0, 1, 0x68, 0xCE]);
            }
            es.extend([0, 0, 1, if k % 4 == 0 { 0x65 } else { 0x41 }, 0x88, k, k, k]);
            out.extend(pes(0xE0, Some(90000 + 3000 * k as i64), None, &es, true));
            let mut a = vec![0x80, 1, 0, 1];
            a.extend(sync(k));
            out.extend(pes(0xBD, Some(90000 + 2880 * k as i64), None, &a, true));
        }
        out.extend([0, 0, 1, 0xB9]);
        let m = read_with(&mut Cursor::new(&out), true).unwrap();
        assert_eq!(m.form, Form::Ps);
        let v: Vec<(u64, Es)> = m.streams.iter().map(|s| (s.number(), s.es)).collect();
        assert_eq!(v, vec![(0xE0, Es::H264), (0xBD80, Es::Ac3)]);
        let mut r = Cursor::new(&out);
        let mut st = SoundTrack::open(&m, 1);
        let mut n = 0;
        while let Some((pos, f)) = st.next(&mut r).unwrap() {
            assert_eq!((pos, f.data.len(), f.data[7]), (1536 * n as i64, 128, n));
            n += 1;
        }
        assert_eq!(n, 12);
        let mut vt = VideoTrack::open(&m, 0);
        assert_eq!(vt.seek(&mut r, 3000 * 6).unwrap(), Some(3000 * 4));
        // pack 6 overwritten (no start code in it): a loss of sync; the packets before it are followed by junk,
        // so they may have been cut into (picture 5 skipped, then to the next keyframe, 8; sound frame 5
        // skipped); the sound frames after it keep their places
        let packs: Vec<usize> = (0..out.len() - 3).filter(|&i| out[i..i + 4] == [0, 0, 1, 0xBA]).collect();
        let mut holed = out.clone();
        holed[packs[6]..packs[7]].fill(0xFF);
        let m = read_with(&mut Cursor::new(&holed), true).unwrap();
        assert_eq!(m.damage.resyncs, 1);
        let mut r = Cursor::new(&holed);
        let mut vt = VideoTrack::open(&m, 0);
        let mut pics = Vec::new();
        while let Some(a) = vt.next(&mut r).unwrap() {
            pics.push(a.pts / 3000);
        }
        assert_eq!(pics, vec![0, 1, 2, 3, 4, 8, 9, 10, 11]);
        let mut st = SoundTrack::open(&m, 1);
        let mut got = Vec::new();
        while let Some((pos, f)) = st.next(&mut r).unwrap() {
            got.push((pos / 1536, f.data[7] as i64));
        }
        assert_eq!(got, [0, 1, 2, 3, 4, 7, 8, 9, 10, 11].iter().map(|&k| (k, k)).collect::<Vec<_>>());
        // the same as an MPEG-1 system stream: its own pack and packet headers, stuffing and the buffer's size in them
        let mut m1 = Vec::new();
        let mut i = 0;
        while i + 4 <= out.len() {
            match (out[i + 3], pes_head(&out[i..])) {
                (0xBA, _) => {
                    m1.extend([0, 0, 1, 0xBA, 0x21, 0, 1, 0, 1, 0x80, 0, 1]);
                    i += 14 + (out[i + 13] & 7) as usize;
                }
                (0xBD | 0xE0, Some(h)) => {
                    let n = u16::from_be_bytes([out[i + 4], out[i + 5]]) as usize;
                    let mut body = vec![0xFF, 0xFF, 0x60, 0x20];
                    let stamps = &out[i + 9..i + h.payload];
                    match h.pts {
                        Some(_) => body.extend(&stamps[..if h.dts.is_some() { 10 } else { 5 }]),
                        None => body.push(0x0F),
                    }
                    body.extend(&out[i + h.payload..i + 6 + n]);
                    m1.extend([0, 0, 1, out[i + 3], (body.len() >> 8) as u8, body.len() as u8]);
                    m1.extend(body);
                    i += 6 + n;
                }
                _ => {
                    let n = if out[i + 3] == 0xB9 { 4 } else { 6 + u16::from_be_bytes([out[i + 4], out[i + 5]]) as usize };
                    m1.extend(&out[i..(i + n).min(out.len())]);
                    i += n;
                }
            }
        }
        let (a, b) = (read(&mut Cursor::new(&out)).unwrap(), read(&mut Cursor::new(&m1)).unwrap());
        assert_eq!((a.form, b.form), (Form::Ps, Form::OldPs));
        let all = |m: &Mpeg, d: &[u8]| {
            let mut v = VideoTrack::open(m, 0);
            let mut got = Vec::new();
            while let Some(a) = v.next(&mut Cursor::new(d)).unwrap() {
                got.push((a.pts, a.au.data));
            }
            got
        };
        let (a, b) = (all(&a, &out), all(&b, &m1));
        assert_eq!(a.len(), 12);
        assert!(a == b, "the same pictures at the same times");
    }

    #[test]
    fn dvd_lpcm_24_bit_groups_become_plain_samples() {
        let l = Lpcm::parse(0x81).unwrap();
        assert_eq!((l.bits, l.rate, l.channels, l.group()), (24, 48000, 2, 12));
        // two samples of two channels: highs A1 A2 B1 B2 (16 bits each), then lows a1 a2 b1 b2
        let d = [0x11, 0x12, 0x21, 0x22, 0x31, 0x32, 0x41, 0x42, 0x13, 0x23, 0x33, 0x43];
        let mut out = Vec::new();
        lpcm_plain(&l, &d, &mut out);
        assert_eq!(out, vec![0x11, 0x12, 0x13, 0x21, 0x22, 0x23, 0x31, 0x32, 0x33, 0x41, 0x42, 0x43]);
        assert_eq!(Lpcm::parse(0x01).map(|l| (l.bits, l.channels)), Some((16, 2)));
        // 6 channels: units of four values in channel order run on across samples (s0 c0-c3, then s0 c4-c5
        // with s1 c0-c1, then s1 c2-c5): two samples a group of 36 octets
        let l = Lpcm::parse(0x85).unwrap();
        assert_eq!((l.bits, l.channels, l.group(), l.group_samples()), (24, 6, 36, 2));
        let values: Vec<u32> = (0..12).map(|v| 0x10_0000 * (v + 1) + 0x0101 * v).collect();
        let mut d = Vec::new();
        for u in values.chunks(4) {
            u.iter().for_each(|v| d.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8]));
            u.iter().for_each(|v| d.push(*v as u8));
        }
        let mut out = Vec::new();
        lpcm_plain(&l, &d, &mut out);
        let want: Vec<u8> = values.iter().flat_map(|v| [(v >> 16) as u8, (v >> 8) as u8, *v as u8]).collect();
        assert_eq!(out, want);
        // mono: four samples a group
        assert_eq!(Lpcm::parse(0x80).map(|l| (l.group(), l.group_samples())), Some((12, 4)));
    }

    #[test]
    fn lpcm_groups_are_found_again_after_a_seek() {
        // 6 channels of 24 bits, each a slow sine of its own; units of 4 values (highs, then lows) in channel order
        let l = Lpcm::parse(0x85).unwrap();
        let value = |s: usize, c: usize| ((s as f64 * (0.01 + 0.003 * c as f64)).sin() * 3_000_000.0) as i32;
        let values: Vec<i32> = (0..2000).flat_map(|s| (0..6).map(move |c| value(s, c))).collect();
        let mut stream = Vec::new();
        for u in values.as_chunks::<4>().0 {
            u.iter().for_each(|v| stream.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8]));
            u.iter().for_each(|v| stream.push(*v as u8));
        }
        let packet = |k: usize| Pes { key: 0, pts: Some(90000 + 210 * k as i64), dts: None, data: stream[1998 * k..1998 * (k + 1)].to_vec(), pos: 0, rai: false, damaged: false, lost_before: false, lpcm: Some(0x85), holes: Vec::new(), incomplete: false };
        let plain = |f: &Frame| {
            let mut out = Vec::new();
            lpcm_plain(&l, &f.data, &mut out);
            out.as_chunks::<3>().0.iter().map(|b| i32::from_be_bytes([b[0], b[1], b[2], 0]) >> 8).collect::<Vec<i32>>()
        };
        let mut f = Frames::new(Es::DvdLpcm, Some(l));
        f.push(&packet(0));
        f.push(&packet(1));
        let first = f.take(false).unwrap();
        assert_eq!(plain(&first)[..12], values[..12]);
        // a seek to packet 3: it starts at sample 333 (octet 5994, 6 into a unit, 18 into a group); the first
        // whole group is sample 334
        f.reset();
        f.push(&packet(3));
        f.push(&packet(4));
        let mut got = Vec::new();
        while let Some(fr) = f.take(false) {
            if !fr.damaged {
                got = plain(&fr);
                break;
            }
        }
        assert_eq!(got[..60], values[334 * 6..334 * 6 + 60]);
        // control: the unit boundary alone (6 octets in) starts the samples on channel 2 of sample 333
        let mut wrong = Vec::new();
        lpcm_plain(&l, &stream[5994 + 6..5994 + 6 + 36], &mut wrong);
        let wrong: Vec<i32> = wrong.as_chunks::<3>().0.iter().map(|b| i32::from_be_bytes([b[0], b[1], b[2], 0]) >> 8).collect();
        assert_ne!(wrong[..6], values[334 * 6..334 * 6 + 6]);
    }

    #[test]
    fn crc32_matches_annex_a() {
        // a section with its CRC appended checks to 0; one octet changed does not
        let mut s = section(0, 1, &[0, 1, 0xF0, 0]);
        assert_eq!(crc32(&s), 0);
        s[4] ^= 1;
        assert_ne!(crc32(&s), 0);
    }

    /// MPEG-2 video access units: cut at a sequence header, GOP header or picture start code after a picture's
    /// slices, a field pair kept together, and each with the time stamp of the packet its first start code is in.
    /// After a restart in the middle of a picture, its tail (slices only) is no access unit and does not take the
    /// next one's time stamp (a seek into a VOB placed the keyframe a frame late before).
    #[test]
    fn mpeg2_access_units_are_cut_at_headers_and_keep_their_time_stamps() {
        use crate::mpeg2::tests::{picture, sequence, slice, Writer};
        use crate::mpeg2::{BOTTOM_FIELD, I, P, TOP_FIELD};
        let pes = |data: Vec<u8>, pts: Option<i64>| Pes { data, pts, ..Default::default() };
        let mut key = Writer::default();
        sequence(&mut key, 1, false);
        picture(&mut key, 0, I, 3, false);
        slice(&mut key, 1, 7, 0, false);
        let mut pair = Writer::default();
        picture(&mut pair, 1, P, TOP_FIELD as u32, false);
        slice(&mut pair, 1, 7, 0, false);
        picture(&mut pair, 1, P, BOTTOM_FIELD as u32, false);
        slice(&mut pair, 1, 7, 0, false);
        let mut a = Aus::new_mpeg2();
        a.push(&pes(key.d.clone(), Some(1000)));
        a.push(&pes(pair.d.clone(), Some(2000)));
        a.push(&pes(key.d.clone(), Some(3000)));
        let mut got = Vec::new();
        while let Some(u) = a.take(false) {
            got.push(u);
        }
        if let Some(u) = a.take(true) {
            got.push(u);
        }
        let seen: Vec<(usize, Option<i64>, bool)> = got.iter().map(|u| (u.data.len(), u.pts, u.key)).collect();
        assert_eq!(seen, vec![(key.d.len(), Some(1000), true), (pair.d.len(), Some(2000), false), (key.d.len(), Some(3000), true)]);

        // a restart into the middle of a picture: its last slice, then the next keyframe in the same packet
        let mut tail = Writer::default();
        slice(&mut tail, 36, 3, 0, false);
        let mut a = Aus::new_mpeg2();
        let mut first = tail.d.clone();
        first.extend_from_slice(&key.d);
        a.push(&pes(first, Some(5000)));
        a.push(&pes(pair.d.clone(), Some(6000)));
        let u = a.take(false).unwrap();
        assert_eq!((u.data.len(), u.pts, u.key), (key.d.len(), Some(5000), true));
    }
}
