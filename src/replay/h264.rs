//! The parts of an H.264 stream the Direct3D 12 encoder leaves to the program: the sequence and picture headers. Also
//! splits a finished picture into its NAL units, the form MP4 keeps them in.

/// Writes bits, most significant first, with the Exp-Golomb codes H.264 uses.
struct Bits {
    out: Vec<u8>,
    n: u32,
}

impl Bits {
    fn new(nal: u8) -> Bits {
        Bits { out: vec![nal], n: 0 }
    }
    fn u(&mut self, bits: u32, v: u32) -> &mut Bits {
        for i in (0..bits).rev() {
            if self.n.is_multiple_of(8) {
                self.out.push(0);
            }
            if (v >> i) & 1 == 1 {
                *self.out.last_mut().unwrap() |= 0x80 >> (self.n % 8);
            }
            self.n += 1;
        }
        self
    }
    fn ue(&mut self, v: u32) -> &mut Bits {
        let len = 32 - (v + 1).leading_zeros();
        self.u(len - 1, 0).u(len, v + 1)
    }
    fn se(&mut self, v: i32) -> &mut Bits {
        self.ue(if v > 0 { v as u32 * 2 - 1 } else { v.unsigned_abs() * 2 })
    }
    /// Ends the unit and escapes byte runs that would look like a start code.
    fn done(mut self) -> Vec<u8> {
        self.u(1, 1);
        let mut v = Vec::with_capacity(self.out.len() + 4);
        let mut zeros = 0;
        for b in self.out {
            if zeros >= 2 && b <= 3 {
                v.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            v.push(b);
        }
        v
    }
}

pub const LOG2_FRAME_NUM: u32 = 8;

/// Lowest level (times ten) that allows this size, speed and rate, limited to 5.2.
pub fn level(w: u32, h: u32, fps: u32, bitrate: u64) -> u32 {
    let mbs = w.div_ceil(16) * h.div_ceil(16);
    // level, macroblocks per second, macroblocks per picture, bits per second in High profile
    const T: [(u32, u32, u32, u64); 9] = [
        (31, 108_000, 3_600, 17_500_000),
        (32, 216_000, 5_120, 25_000_000),
        (40, 245_760, 8_192, 25_000_000),
        (41, 245_760, 8_192, 62_500_000),
        (42, 522_240, 8_704, 62_500_000),
        (50, 589_824, 22_080, 168_750_000),
        (51, 983_040, 36_864, 300_000_000),
        (52, 2_073_600, 36_864, 300_000_000),
        (52, u32::MAX, u32::MAX, u64::MAX),
    ];
    T.iter().find(|t| mbs * fps <= t.1 && mbs <= t.2 && bitrate <= t.3).map_or(52, |t| t.0)
}

/// High profile, one reference, pictures in display order, BT.709 limited range, square pixels.
pub fn sps(w: u32, h: u32, fps: u32, level: u32) -> Vec<u8> {
    let (mw, mh) = (w.div_ceil(16), h.div_ceil(16));
    let mut b = Bits::new(0x67);
    b.u(8, 100).u(8, 0).u(8, level).ue(0); // profile, constraints, level, id
    b.ue(1).ue(0).ue(0).u(1, 0).u(1, 0); // 4:2:0, 8 bits, 8 bits, no bypass, no scaling lists
    b.ue(LOG2_FRAME_NUM - 4).ue(2).ue(1).u(1, 0); // frame number size, order type 2 (output = coding order), 1 reference, no gaps
    b.ue(mw - 1).ue(mh - 1).u(1, 1).u(1, 1); // size, progressive, direct 8x8
    let (cx, cy) = ((mw * 16 - w) / 2, (mh * 16 - h) / 2);
    if cx + cy > 0 {
        b.u(1, 1).ue(0).ue(cx).ue(0).ue(cy);
    } else {
        b.u(1, 0);
    }
    b.u(1, 1); // extra information follows
    b.u(1, 1).u(8, 1); // square pixels
    b.u(1, 0); // overscan
    b.u(1, 1).u(3, 5).u(1, 0).u(1, 1).u(8, 1).u(8, 1).u(8, 1); // limited range, BT.709
    b.u(1, 0); // chroma position
    b.u(1, 1).u(32, 1).u(32, fps * 2).u(1, 0); // timing
    b.u(1, 0).u(1, 0).u(1, 0); // no buffering model, no picture structure
    b.u(1, 1).u(1, 1).ue(0).ue(0).ue(16).ue(16).ue(0).ue(1); // nothing to reorder, one picture kept
    b.done()
}

pub fn pps(cabac: bool, transform8: bool) -> Vec<u8> {
    let mut b = Bits::new(0x68);
    b.ue(0).ue(0).u(1, cabac as u32).u(1, 0).ue(0); // ids, entropy coder, field order, one slice group
    b.ue(0).ue(0).u(1, 0).u(2, 0); // one reference each way, no weighting
    b.se(0).se(0).se(0); // quantizer starts at 26, no chroma offset
    b.u(1, 1).u(1, 0).u(1, 0); // deblocking control present, no constrained intra, no redundant pictures
    b.u(1, transform8 as u32).u(1, 0).se(0);
    b.done()
}

/// The NAL units of a picture that uses start codes (00 00 01), without them.
pub fn units(b: &[u8]) -> Vec<&[u8]> {
    let mut at = vec![];
    let mut i = 0;
    while i + 3 <= b.len() {
        // Steps of up to 3: only the third byte needs a look most of the time.
        match b[i + 2] {
            0 => i += 1,
            1 if b[i] == 0 && b[i + 1] == 0 => {
                at.push(i + 3);
                i += 3;
            }
            _ => i += 3,
        }
    }
    let mut out = vec![];
    for (k, &s) in at.iter().enumerate() {
        let mut e = at.get(k + 1).map_or(b.len(), |n| n - 3);
        while e > s && b[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&b[s..e]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golomb_codes() {
        let mut b = Bits::new(0);
        b.ue(0).ue(1).ue(2).ue(3).se(1).se(-1); // 1 010 011 00100 010 011
        assert_eq!(&b.out[1..], &[0b1010_0110, 0b0100_0100, 0b1100_0000]);
    }

    #[test]
    fn headers_have_no_false_start_code() {
        for (w, h) in [(3440, 1440), (2580, 1080), (1920, 1080), (1280, 720)] {
            for v in [sps(w, h, 60, 51), pps(true, true)] {
                assert!(!v.windows(3).any(|x| x[0] == 0 && x[1] == 0 && x[2] < 3), "{w}x{h}");
            }
        }
    }

    #[test]
    fn levels() {
        assert_eq!(level(1280, 720, 30, 4_000_000), 31);
        assert_eq!(level(1920, 1080, 60, 12_000_000), 42);
        assert_eq!(level(3440, 1440, 60, 29_000_000), 52);
    }

    #[test]
    fn splits_units() {
        let b = [0, 0, 0, 1, 0x67, 5, 6, 0, 0, 1, 0x68, 7, 0, 0, 0, 1, 0x65, 9, 0, 9];
        assert_eq!(units(&b), vec![&[0x67u8, 5, 6][..], &[0x68, 7], &[0x65, 9, 0, 9]]);
    }
}
