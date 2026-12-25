//! A small QR code encoder, so the phone can scan the link instead of typing
//! it. Byte mode, error correction level M (survives ~15% damage), versions
//! 1-40. Written from the ISO/IEC 18004 spec, following the structure of
//! Project Nayuki's reference encoder (a great read if you want the details).
//!
//! The steps:
//!   1. pack the text into data bytes (mode, length, bytes, padding)
//!   2. add Reed-Solomon error-correction bytes, split into interleaved blocks
//!   3. draw fixed patterns (finders, timing, alignment), then the data in a
//!      zig-zag, then XOR a mask over it so it scans well
//!   4. write which mask was used into the "format" bits

/// Error-correction bytes per block, indexed by version (level M).
const ECC_PER_BLOCK: [u8; 41] = [
    0, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26, 30, 22, 22, 24, 24, 28, 28, 26, 26, 26, 26, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
];
/// Number of error-correction blocks, indexed by version (level M).
const NUM_BLOCKS: [u8; 41] = [
    0, 1, 1, 1, 2, 2, 4, 4, 4, 5, 5, 5, 8, 9, 9, 10, 10, 11, 13, 14, 16, 17, 17, 18, 20, 21, 23, 25, 26, 28, 29,
    31, 33, 35, 37, 38, 40, 43, 45, 47, 49,
];
/// Level M in the format bits (the spec's odd numbering: L=1, M=0, Q=3, H=2).
const FORMAT_BITS_LEVEL_M: u32 = 0;

pub struct QrCode {
    version: usize,
    size: usize,
    /// Row-major, `true` = dark.
    modules: Vec<bool>,
    /// Marks fixed patterns, which data and masks must not touch.
    is_function: Vec<bool>,
}

impl QrCode {
    /// Encode `data` in the smallest version that fits. `None` if too long.
    pub fn encode(data: &[u8]) -> Option<QrCode> {
        let version = (1..=40).find(|&v| bits_needed(data.len(), v).is_some_and(|b| b <= data_codewords(v) * 8))?;
        Some(Self::encode_with(data, version, None))
    }

    /// `mask: None` picks the best of the 8 masks, as the spec says.
    fn encode_with(data: &[u8], version: usize, mask: Option<u8>) -> QrCode {
        // 1. Data bytes: mode "byte" (0100), character count, the bytes.
        let capacity = data_codewords(version) * 8;
        let mut bits = Bits::default();
        bits.push(0b0100, 4);
        bits.push(data.len() as u32, count_bits(version));
        for &b in data {
            bits.push(b as u32, 8);
        }
        bits.push(0, (capacity - bits.0.len()).min(4)); // terminator
        bits.push(0, (8 - bits.0.len() % 8) % 8); // fill up the last byte
        let mut codewords = bits.to_bytes();
        // Pad bytes the spec prescribes, alternating.
        let mut pads = [0xEC, 0x11].into_iter().cycle();
        while codewords.len() < capacity / 8 {
            codewords.push(pads.next().unwrap());
        }

        // 2 + 3. Error correction, fixed patterns, data.
        let size = version * 4 + 17;
        let mut qr = QrCode { version, size, modules: vec![false; size * size], is_function: vec![false; size * size] };
        qr.draw_function_patterns();
        qr.draw_codewords(&add_ecc_and_interleave(&codewords, version));

        // Try every mask and keep the one with the lowest penalty. Applying a
        // mask twice undoes it (XOR), which is how we "try" one.
        let mask = mask.unwrap_or_else(|| {
            (0..8)
                .min_by_key(|&m| {
                    qr.apply_mask(m);
                    qr.draw_format_bits(m);
                    let penalty = qr.penalty();
                    qr.apply_mask(m);
                    penalty
                })
                .unwrap()
        });
        // 4. Final mask and the format bits that name it.
        qr.apply_mask(mask);
        qr.draw_format_bits(mask);
        qr
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Is the module at column `x`, row `y` dark?
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }

    /// Render for a terminal: two module rows per text line with half-block
    /// characters, black on white (set explicitly, so it scans in dark themes
    /// too), with the light border scanners need around it.
    pub fn to_terminal(&self) -> String {
        const BORDER: i32 = 4;
        let n = self.size() as i32;
        let dark = |x: i32, y: i32| (0..n).contains(&x) && (0..n).contains(&y) && self.get(x as usize, y as usize);
        let mut out = String::new();
        for y in (-BORDER..n + BORDER).step_by(2) {
            out.push_str("\x1b[30;107m"); // black text on bright white
            for x in -BORDER..n + BORDER {
                out.push(match (dark(x, y), dark(x, y + 1)) {
                    (false, false) => ' ',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (true, true) => '█',
                });
            }
            out.push_str("\x1b[0m\n"); // reset colours
        }
        out
    }

    // ------------------------------------------------------------ drawing
    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        let i = y * self.size + x;
        self.modules[i] = dark;
        self.is_function[i] = true;
    }

    fn draw_function_patterns(&mut self) {
        let size = self.size;
        // Timing patterns: alternating line along row 6 and column 6.
        for i in 0..size {
            self.set_function(6, i, i % 2 == 0);
            self.set_function(i, 6, i % 2 == 0);
        }
        // The three big squares in the corners.
        self.draw_finder(3, 3);
        self.draw_finder(size - 4, 3);
        self.draw_finder(3, size - 4);
        // Small alignment squares, except where they'd overlap the finders.
        let pos = alignment_positions(self.version);
        let last = pos.len().saturating_sub(1);
        for (i, &y) in pos.iter().enumerate() {
            for (j, &x) in pos.iter().enumerate() {
                let on_finder = (i == 0 && j == 0) || (i == 0 && j == last) || (i == last && j == 0);
                if !on_finder {
                    self.draw_alignment(x, y);
                }
            }
        }
        self.draw_format_bits(0); // reserve the area; real bits come later
        self.draw_version();
    }

    fn draw_finder(&mut self, cx: usize, cy: usize) {
        for dy in -4i32..=4 {
            for dx in -4i32..=4 {
                let ring = dx.abs().max(dy.abs()); // 0 = centre, 4 = outer border
                let (x, y) = (cx as i32 + dx, cy as i32 + dy);
                if (0..self.size as i32).contains(&x) && (0..self.size as i32).contains(&y) {
                    self.set_function(x as usize, y as usize, ring != 2 && ring != 4);
                }
            }
        }
    }

    fn draw_alignment(&mut self, cx: usize, cy: usize) {
        for dy in -2i32..=2 {
            for dx in -2i32..=2 {
                let ring = dx.abs().max(dy.abs());
                self.set_function((cx as i32 + dx) as usize, (cy as i32 + dy) as usize, ring != 1);
            }
        }
    }

    /// 15 bits saying "level M, mask N", protected by a BCH code and written
    /// twice (around the top-left finder, and split between the other two).
    fn draw_format_bits(&mut self, mask: u8) {
        let data = FORMAT_BITS_LEVEL_M << 3 | mask as u32;
        let mut rem = data;
        for _ in 0..10 {
            rem = (rem << 1) ^ ((rem >> 9) * 0x537);
        }
        let bits = (data << 10 | rem) ^ 0x5412;
        let bit = |i: usize| (bits >> i) & 1 != 0;
        let size = self.size;
        for i in 0..=5 {
            self.set_function(8, i, bit(i));
        }
        self.set_function(8, 7, bit(6));
        self.set_function(8, 8, bit(7));
        self.set_function(7, 8, bit(8));
        for i in 9..15 {
            self.set_function(14 - i, 8, bit(i));
        }
        for i in 0..8 {
            self.set_function(size - 1 - i, 8, bit(i));
        }
        for i in 8..15 {
            self.set_function(8, size - 15 + i, bit(i));
        }
        self.set_function(8, size - 8, true); // the "dark module", always dark
    }

    /// Versions 7+ also store the version number, near two of the finders.
    fn draw_version(&mut self) {
        if self.version < 7 {
            return;
        }
        let mut rem = self.version as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
        }
        let bits = (self.version as u32) << 12 | rem;
        for i in 0..18 {
            let dark = (bits >> i) & 1 != 0;
            let (a, b) = (self.size - 11 + i % 3, i / 3);
            self.set_function(a, b, dark);
            self.set_function(b, a, dark);
        }
    }

    /// Place the data bits in two-column strips, zig-zagging up and down from
    /// the bottom-right corner, skipping fixed patterns.
    fn draw_codewords(&mut self, data: &[u8]) {
        let size = self.size;
        let mut i = 0;
        let mut right = size as i32 - 1;
        while right >= 1 {
            if right == 6 {
                right = 5; // column 6 is the vertical timing pattern
            }
            let upward = (right + 1) & 2 == 0;
            for vert in 0..size {
                let y = if upward { size - 1 - vert } else { vert };
                for j in 0..2 {
                    let x = (right - j) as usize;
                    if !self.is_function[y * size + x] && i < data.len() * 8 {
                        self.modules[y * size + x] = (data[i >> 3] >> (7 - (i & 7))) & 1 != 0;
                        i += 1;
                    }
                }
            }
            right -= 2;
        }
    }

    /// XOR one of the 8 standard patterns over the data area.
    fn apply_mask(&mut self, mask: u8) {
        for y in 0..self.size {
            for x in 0..self.size {
                let flip = match mask {
                    0 => (x + y) % 2 == 0,
                    1 => y % 2 == 0,
                    2 => x % 3 == 0,
                    3 => (x + y) % 3 == 0,
                    4 => (x / 3 + y / 2) % 2 == 0,
                    5 => x * y % 2 + x * y % 3 == 0,
                    6 => (x * y % 2 + x * y % 3) % 2 == 0,
                    7 => ((x + y) % 2 + x * y % 3) % 2 == 0,
                    _ => unreachable!("there are only 8 masks"),
                };
                let i = y * self.size + x;
                if flip && !self.is_function[i] {
                    self.modules[i] = !self.modules[i];
                }
            }
        }
    }

    /// The spec's score for how hard a symbol is to scan (lower is better):
    /// long runs, 2x2 blocks, finder-like patterns, and dark/light imbalance.
    fn penalty(&self) -> i64 {
        let size = self.size;
        let mut result = 0;
        for by_column in [false, true] {
            for a in 0..size {
                let (mut color, mut run) = (false, 0);
                let mut history = [0usize; 7];
                for b in 0..size {
                    let c = if by_column { self.get(a, b) } else { self.get(b, a) };
                    if c == color {
                        run += 1;
                        if run == 5 {
                            result += 3;
                        } else if run > 5 {
                            result += 1;
                        }
                    } else {
                        self.push_run(run, &mut history);
                        if !color {
                            result += self.finder_like(&history) * 40;
                        }
                        color = c;
                        run = 1;
                    }
                }
                // End of line: count the light border after it as a light run.
                if color {
                    self.push_run(run, &mut history);
                    run = 0;
                }
                self.push_run(run + size, &mut history);
                result += self.finder_like(&history) * 40;
            }
        }
        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let c = self.get(x, y);
                if c == self.get(x + 1, y) && c == self.get(x, y + 1) && c == self.get(x + 1, y + 1) {
                    result += 3;
                }
            }
        }
        let dark = self.modules.iter().filter(|&&m| m).count() as i64;
        let total = (size * size) as i64;
        // How many 5% steps away from 50% dark, rounded up, minus one.
        let k = ((dark * 20 - total * 10).abs() + total - 1) / total - 1;
        result + k * 10
    }

    /// Remember the length of the run that just ended (newest first).
    fn push_run(&self, mut len: usize, history: &mut [usize; 7]) {
        if history[0] == 0 {
            len += self.size; // the light border before the line
        }
        history.copy_within(0..6, 1);
        history[0] = len;
    }

    /// 1:1:3:1:1 runs with light space on one side look like a finder.
    fn finder_like(&self, h: &[usize; 7]) -> i64 {
        let n = h[1];
        let core = n > 0 && h[2] == n && h[3] == n * 3 && h[4] == n && h[5] == n;
        (core && h[0] >= n * 4 && h[6] >= n) as i64 + (core && h[6] >= n * 4 && h[0] >= n) as i64
    }
}

// ---------------------------------------------------------------- sizes
/// Bits for the character count field: wider in bigger versions.
fn count_bits(version: usize) -> usize {
    if version <= 9 {
        8
    } else {
        16
    }
}

fn bits_needed(len: usize, version: usize) -> Option<usize> {
    let cc = count_bits(version);
    (len < 1 << cc).then_some(4 + cc + 8 * len)
}

/// Modules left for data + error correction after all fixed patterns.
fn raw_data_modules(version: usize) -> usize {
    let mut result = (16 * version + 128) * version + 64;
    if version >= 2 {
        let n = version / 7 + 2;
        result -= (25 * n - 10) * n - 55;
        if version >= 7 {
            result -= 36;
        }
    }
    result
}

fn data_codewords(version: usize) -> usize {
    raw_data_modules(version) / 8 - ECC_PER_BLOCK[version] as usize * NUM_BLOCKS[version] as usize
}

/// Centre coordinates of the alignment patterns (same for rows and columns).
fn alignment_positions(version: usize) -> Vec<usize> {
    if version == 1 {
        return Vec::new();
    }
    let n = version / 7 + 2;
    let step = (version * 8 + n * 3 + 5) / (n * 4 - 4) * 2;
    let last = version * 4 + 17 - 7;
    let mut result = vec![6];
    result.extend((1..n).map(|i| last - (n - 1 - i) * step));
    result
}

// ---------------------------------------------------------------- Reed-Solomon
/// Split data into blocks, add error-correction bytes to each, and interleave
/// them (byte 0 of every block, then byte 1, ...), so a scratch across the
/// symbol damages several blocks a little instead of one block a lot.
fn add_ecc_and_interleave(data: &[u8], version: usize) -> Vec<u8> {
    let num_blocks = NUM_BLOCKS[version] as usize;
    let ecc_len = ECC_PER_BLOCK[version] as usize;
    let raw = raw_data_modules(version) / 8;
    let num_short = num_blocks - raw % num_blocks; // these hold one byte less
    let short_len = raw / num_blocks;
    let divisor = rs_divisor(ecc_len);

    let mut blocks = Vec::with_capacity(num_blocks);
    let mut k = 0;
    for i in 0..num_blocks {
        let len = short_len - ecc_len + usize::from(i >= num_short);
        let dat = &data[k..k + len];
        k += len;
        let mut block = dat.to_vec();
        if i < num_short {
            block.push(0); // placeholder so all blocks line up; skipped below
        }
        block.extend(rs_remainder(dat, &divisor));
        blocks.push(block);
    }

    let mut result = Vec::with_capacity(raw);
    for i in 0..blocks[0].len() {
        for (j, block) in blocks.iter().enumerate() {
            if i != short_len - ecc_len || j >= num_short {
                result.push(block[i]);
            }
        }
    }
    result
}

/// Multiply in GF(2^8) with the QR polynomial x^8 + x^4 + x^3 + x^2 + 1.
fn gf_mul(x: u8, y: u8) -> u8 {
    let mut z: u32 = 0;
    for i in (0..8).rev() {
        z = (z << 1) ^ ((z >> 7) * 0x11D);
        z ^= ((y as u32 >> i) & 1) * x as u32;
    }
    z as u8
}

/// Generator polynomial (x - 2^0)(x - 2^1)...(x - 2^(degree-1)), leading 1 dropped.
fn rs_divisor(degree: usize) -> Vec<u8> {
    let mut result = vec![0u8; degree];
    result[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            result[j] = gf_mul(result[j], root);
            if j + 1 < degree {
                result[j] ^= result[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    result
}

/// The error-correction bytes: the remainder of dividing `data` by the divisor.
fn rs_remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0u8; divisor.len()];
    for &b in data {
        let factor = b ^ result.remove(0);
        result.push(0);
        for (r, &d) in result.iter_mut().zip(divisor) {
            *r ^= gf_mul(d, factor);
        }
    }
    result
}

/// A growable list of bits, most significant first.
#[derive(Default)]
struct Bits(Vec<bool>);

impl Bits {
    fn push(&mut self, value: u32, count: usize) {
        self.0.extend((0..count).rev().map(|i| (value >> i) & 1 != 0));
    }
    fn to_bytes(&self) -> Vec<u8> {
        self.0.chunks(8).map(|c| c.iter().fold(0u8, |acc, &b| acc << 1 | b as u8)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One text line per row, '#' = dark.
    fn ascii(qr: &QrCode) -> String {
        (0..qr.size())
            .map(|y| (0..qr.size()).map(|x| if qr.get(x, y) { '#' } else { '.' }).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn picks_smallest_version() {
        assert_eq!(QrCode::encode(b"hi").unwrap().size(), 21); // version 1
        let link = b"http://192.168.100.200:8787/?k=abcdefghjkmn";
        assert!(QrCode::encode(link).unwrap().size() <= 33); // version 4 or less
        assert!(QrCode::encode(&[b'a'; 3000]).is_none(), "too long for any version");
    }

    #[test]
    fn gf_math() {
        assert_eq!(gf_mul(0, 7), 0);
        assert_eq!(gf_mul(1, 0x53), 0x53);
        assert_eq!(gf_mul(2, 0x80), 0x1D); // wraps around the polynomial
    }

    /// Checked module-for-module against the Python `qrcode` library (same
    /// version, level and mask), and decoded with OpenCV. Versions 3, 7 and 15
    /// and all 8 masks were checked the same way while writing this encoder.
    #[test]
    fn matches_reference_encoder() {
        let expected = "\
#######..##...#######
#.....#.##....#.....#
#.###.#..#.##.#.###.#
#.###.#...##..#.###.#
#.###.#.##..#.#.###.#
#.....#.....#.#.....#
#######.#.#.#.#######
..........###........
#.#.#.#..#.#....#..#.
..#.##....#...#....##
.#.#..#.###.#...#####
##..#.........#....#.
.##.#.##..#.#.#.#....
........####.#.#..###
#######...##.###..###
#.....#...####.##....
#.###.#.#.##.###...##
#.###.#..#....##..##.
#.###.#.###.#...#.#.#
#.....#..#....#.#..#.
#######.###.#.##...##
";
        assert_eq!(ascii(&QrCode::encode_with(b"hello", 1, Some(0))), expected);
    }

    #[test]
    fn version_7_has_version_info() {
        // Versions 7+ carry an extra 6x3 block; a wrong BCH code breaks scanning.
        let qr = QrCode::encode(&[b'x'; 120]).unwrap();
        assert_eq!(qr.version, 7);
        // Version 7's code is 000111 110010 010100 (spec Annex D).
        let bits: u32 = (0..18).fold(0, |acc, i| acc | (qr.get(qr.size() - 11 + i % 3, i / 3) as u32) << i);
        assert_eq!(bits, 0x07C94);
    }
}
