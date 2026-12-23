//! PNG encoding.
//!
//! Encoding is most of the cost of a text or multi-photo render, so the default
//! fast path ([`encode_png`]) fuses the PNG `Sub` row filter with the fixed
//! dynamic-Huffman deflate encoding from `fdeflate` (MIT OR Apache-2.0,
//! image-rs), SIMD `Adler-32`, and `CRC-32`. Because each scanline starts with
//! an empty zero-run and `Sub` depends only on the same row's previous pixel,
//! scanline strips encode independently in parallel on native targets and then
//! splice into one deterministic single-block zlib stream — producing identical
//! bytes on native and WASM regardless of thread count.
//!
//! [`encode_png_best`] trades time for size with the upstream high deflate and
//! adaptive row filtering, for artifacts people archive.

use crate::paint::Pixmap;

/// Encodes a pixmap as an 8-bit RGBA PNG, tuned for speed and determinism.
///
/// Returns an empty vector only if the encoder itself fails.
pub fn encode_png(p: &Pixmap) -> Vec<u8> {
    if p.width == 0 || p.height == 0 || p.rgba.len() != p.width as usize * p.height as usize * 4 {
        return encode(p, png::Compression::Fast, png::Filter::Sub);
    }
    encode_fast_rgba(p)
}

/// Encodes a pixmap as an 8-bit RGBA PNG, tuned for size.
pub fn encode_png_best(p: &Pixmap) -> Vec<u8> {
    encode(p, png::Compression::High, png::Filter::Adaptive)
}

fn encode(p: &Pixmap, compression: png::Compression, filter: png::Filter) -> Vec<u8> {
    let mut out = Vec::with_capacity(1024 + p.rgba.len() / 8);
    {
        let mut enc = png::Encoder::new(&mut out, p.width, p.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(compression);
        enc.set_filter(filter);
        let Ok(mut w) = enc.write_header() else {
            return Vec::new();
        };
        if w.write_image_data(&p.rgba).is_err() {
            return Vec::new();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Fused, parallel, deterministic fdeflate + Sub PNG encoder
//
// Tables and 429-bit zlib + dynamic-Huffman block header match `fdeflate` 0.3
// (dual-licensed MIT OR Apache-2.0, image-rs contributors).
// ---------------------------------------------------------------------------

/// 2-byte zlib header (`0x78, 0x01`) + `BFINAL=1, BTYPE=10` dynamic Huffman
/// header (`53 * 8 + 5 = 429` bits; the top 3 bits of byte 53 are zero).
const HEADER: [u8; 54] = [
    120, 1, 237, 192, 3, 160, 36, 89, 150, 198, 241, 255, 119, 238, 141, 200, 204, 167, 114, 75,
    99, 174, 109, 219, 182, 109, 219, 182, 109, 219, 182, 109, 105, 140, 158, 150, 74, 175, 158,
    50, 51, 34, 238, 249, 118, 183, 106, 122, 166, 135, 59, 107, 213, 15,
];
const HEADER_BITS: u64 = 53 * 8 + 5;

const HUFFMAN_LENGTHS: [u8; 286] = [
    2, 3, 4, 5, 5, 6, 6, 7, 7, 7, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10, 10, 10,
    10, 10, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 11, 11, 11, 11, 11, 11,
    11, 11, 11, 10, 11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 9, 9, 9, 9, 9, 8, 9, 8, 8, 8, 8, 8, 7,
    7, 7, 6, 6, 6, 5, 4, 3, 12, 12, 12, 9, 9, 11, 10, 11, 11, 10, 11, 11, 11, 11, 11, 11, 12, 11,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 9,
];

const HUFFMAN_CODES: [u16; 286] = compute_codes(&HUFFMAN_LENGTHS);

const LENGTH_TO_SYMBOL: [u16; 256] = [
    257, 258, 259, 260, 261, 262, 263, 264, 265, 265, 266, 266, 267, 267, 268, 268, 269, 269, 269,
    269, 270, 270, 270, 270, 271, 271, 271, 271, 272, 272, 272, 272, 273, 273, 273, 273, 273, 273,
    273, 273, 274, 274, 274, 274, 274, 274, 274, 274, 275, 275, 275, 275, 275, 275, 275, 275, 276,
    276, 276, 276, 276, 276, 276, 276, 277, 277, 277, 277, 277, 277, 277, 277, 277, 277, 277, 277,
    277, 277, 277, 277, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278, 278,
    278, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 279, 280, 280,
    280, 280, 280, 280, 280, 280, 280, 280, 280, 280, 280, 280, 280, 280, 281, 281, 281, 281, 281,
    281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281, 281,
    281, 281, 281, 281, 281, 281, 281, 281, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282,
    282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282, 282,
    282, 282, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283,
    283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 283, 284, 284, 284, 284,
    284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284, 284,
    284, 284, 284, 284, 284, 284, 284, 284, 285,
];

const LENGTH_TO_LEN_EXTRA: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5,
    5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 0,
];

const fn compute_codes(lengths: &[u8; 286]) -> [u16; 286] {
    let mut codes = [0u16; 286];
    let mut code = 0u32;
    let mut len = 1u8;
    while len <= 16 {
        let mut i = 0;
        while i < 286 {
            if lengths[i] == len {
                codes[i] = (code as u16).reverse_bits() >> (16 - len);
                code += 1;
            }
            i += 1;
        }
        code <<= 1;
        len += 1;
    }
    assert!(code == 2 << 16, "invalid huffman table");
    codes
}

/// Pre-encoded zero-run tail entry for `run` remaining zeros (`5..=258`):
/// `(bits, nbits)` packing length symbol + extra bits + 1-bit zero distance.
const RUN_TAIL: [(u32, u8); 259] = compute_run_tails();

const fn compute_run_tails() -> [(u32, u8); 259] {
    let mut table = [(0u32, 0u8); 259];
    let mut run = 5usize;
    while run <= 258 {
        let sym = LENGTH_TO_SYMBOL[run - 3] as usize;
        let sym_bits = HUFFMAN_CODES[sym] as u32;
        let sym_len = HUFFMAN_LENGTHS[sym];
        let extra_len = LENGTH_TO_LEN_EXTRA[run - 3];
        let extra = if extra_len == 0 {
            0
        } else {
            ((run - 3) as u32) & ((1u32 << extra_len) - 1)
        };
        table[run] = (sym_bits | (extra << sym_len), sym_len + extra_len + 1);
        run += 1;
    }
    table
}

/// Pre-packed `(code as u64, len)` per literal byte so the inner loop hits one
/// cache line per lookup instead of two separate arrays.
#[derive(Clone, Copy)]
struct LitCode {
    bits: u16,
    len: u8,
}

const LIT: [LitCode; 256] = compute_lit_codes();

const fn compute_lit_codes() -> [LitCode; 256] {
    let mut out = [LitCode { bits: 0, len: 0 }; 256];
    let mut i = 0;
    while i < 256 {
        out[i] = LitCode {
            bits: HUFFMAN_CODES[i],
            len: HUFFMAN_LENGTHS[i],
        };
        i += 1;
    }
    out
}

struct BitBuf {
    out: Vec<u8>,
    buf: u64,
    nbits: u8,
    total_bits: u64,
}

impl BitBuf {
    fn with_capacity(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            buf: 0,
            nbits: 0,
            total_bits: 0,
        }
    }

    #[inline(always)]
    fn write_bits(&mut self, bits: u64, nbits: u8) {
        self.buf |= bits << self.nbits;
        self.nbits += nbits;
        self.total_bits += u64::from(nbits);
        if self.nbits >= 64 {
            self.out.extend_from_slice(&self.buf.to_le_bytes());
            self.nbits -= 64;
            let shift = (nbits - self.nbits) as u32;
            self.buf = if shift < 64 { bits >> shift } else { 0 };
        }
    }

    #[inline(always)]
    fn write_run(&mut self, mut run: u32) {
        // First zero as a literal (`code = 0, len = 2`).
        self.write_bits(0, HUFFMAN_LENGTHS[0]);
        run -= 1;
        while run >= 258 {
            let (bits, len) = RUN_TAIL[258];
            self.write_bits(u64::from(bits), len);
            run -= 258;
        }
        if run > 4 {
            let (bits, len) = RUN_TAIL[run as usize];
            self.write_bits(u64::from(bits), len);
        } else if run > 0 {
            self.write_bits(0, run as u8 * HUFFMAN_LENGTHS[0]);
        }
    }

    fn finish(mut self) -> (Vec<u8>, u64) {
        let rem_bytes = (self.nbits as usize).div_ceil(8);
        if rem_bytes > 0 {
            self.out
                .extend_from_slice(&self.buf.to_le_bytes()[..rem_bytes]);
        }
        (self.out, self.total_bits)
    }
}

struct Strip {
    bytes: Vec<u8>,
    bits: u64,
    adler: u32,
    raw_len: usize,
}

#[inline]
fn sub_filter_row(src: &[u8], dst: &mut [u8]) {
    dst[0] = 1; // PNG Filter::Sub
    let body = &mut dst[1..];
    if src.len() >= 4 {
        body[..4].copy_from_slice(&src[..4]);
        let dst_px = body[4..].as_chunks_mut::<4>().0;
        let cur_px = src[4..].as_chunks::<4>().0;
        let prev_px = src[..src.len() - 4].as_chunks::<4>().0;
        for ((d, c), p) in dst_px.iter_mut().zip(cur_px).zip(prev_px) {
            d[0] = c[0].wrapping_sub(p[0]);
            d[1] = c[1].wrapping_sub(p[1]);
            d[2] = c[2].wrapping_sub(p[2]);
            d[3] = c[3].wrapping_sub(p[3]);
        }
    }
}

#[inline]
fn write_filtered_row(bw: &mut BitBuf, data: &[u8]) {
    let mut run = 0u32;
    let (chunks, rem) = data.as_chunks::<8>();
    for &chunk in chunks {
        let ichunk = u64::from_le_bytes(chunk);
        if ichunk == 0 {
            run += 8;
            continue;
        }
        if run > 0 {
            let run_extra = ichunk.trailing_zeros() / 8;
            bw.write_run(run + run_extra);
            run = 0;
            if run_extra > 0 {
                run = ichunk.leading_zeros() / 8;
                for &b in &chunk[run_extra as usize..8 - run as usize] {
                    let c = LIT[b as usize];
                    bw.write_bits(u64::from(c.bits), c.len);
                }
                continue;
            }
        }
        let run_start = ichunk.leading_zeros() / 8;
        if run_start > 0 {
            for &b in &chunk[..8 - run_start as usize] {
                let c = LIT[b as usize];
                bw.write_bits(u64::from(c.bits), c.len);
            }
            run = run_start;
            continue;
        }
        let c0 = LIT[chunk[0] as usize];
        let c1 = LIT[chunk[1] as usize];
        let c2 = LIT[chunk[2] as usize];
        let c3 = LIT[chunk[3] as usize];
        let s1 = c0.len;
        let s2 = s1 + c1.len;
        let s3 = s2 + c2.len;
        let bits0 = u64::from(c0.bits)
            | (u64::from(c1.bits) << s1)
            | (u64::from(c2.bits) << s2)
            | (u64::from(c3.bits) << s3);
        bw.write_bits(bits0, s3 + c3.len);

        let c4 = LIT[chunk[4] as usize];
        let c5 = LIT[chunk[5] as usize];
        let c6 = LIT[chunk[6] as usize];
        let c7 = LIT[chunk[7] as usize];
        let s5 = c4.len;
        let s6 = s5 + c5.len;
        let s7 = s6 + c6.len;
        let bits1 = u64::from(c4.bits)
            | (u64::from(c5.bits) << s5)
            | (u64::from(c6.bits) << s6)
            | (u64::from(c7.bits) << s7);
        bw.write_bits(bits1, s7 + c7.len);
    }
    if run > 0 {
        bw.write_run(run);
    }
    for &b in rem {
        let c = LIT[b as usize];
        bw.write_bits(u64::from(c.bits), c.len);
    }
}

#[inline]
fn is_flat_row(row: &[u8]) -> bool {
    if row.len() < 8 {
        return false;
    }
    let pair = u64::from_ne_bytes([
        row[0], row[1], row[2], row[3], row[0], row[1], row[2], row[3],
    ]);
    let (chunks, rem) = row.as_chunks::<8>();
    if !chunks.iter().all(|&c| u64::from_ne_bytes(c) == pair) {
        return false;
    }
    rem.is_empty() || rem == &row[..4]
}

fn encode_strip(rows: &[u8], stride: usize) -> Strip {
    let nrows = rows.len() / stride;
    let filt_len = stride + 1;
    let raw_len = nrows * filt_len;
    let mut bw = BitBuf::with_capacity(raw_len / 2 + 64);
    let mut row_buf = vec![0u8; filt_len];
    let mut prev_flat = true;
    let mut adler = simd_adler32::Adler32::new();
    for row in rows.chunks_exact(stride) {
        if is_flat_row(row) {
            row_buf[0] = 1;
            row_buf[1..5].copy_from_slice(&row[..4]);
            if !prev_flat {
                row_buf[5..].fill(0);
                prev_flat = true;
            }
            adler.write(&row_buf);
            // Match `write_filtered_row`'s exact 8-byte chunk + literal tail
            // boundary so flat rows emit bit-identical DEFLATE bits.
            let chunk_bytes = filt_len & !7;
            let rem_bytes = filt_len & 7;
            let mut prefix_end = 5usize;
            while prefix_end > 1 && row_buf[prefix_end - 1] == 0 {
                prefix_end -= 1;
            }
            for &b in &row_buf[..prefix_end] {
                let c = LIT[b as usize];
                bw.write_bits(u64::from(c.bits), c.len);
            }
            let run = (chunk_bytes - prefix_end) as u32;
            if run > 0 {
                bw.write_run(run);
            }
            if rem_bytes > 0 {
                bw.write_bits(0, rem_bytes as u8 * HUFFMAN_LENGTHS[0]);
            }
        } else {
            sub_filter_row(row, &mut row_buf);
            prev_flat = false;
            adler.write(&row_buf);
            write_filtered_row(&mut bw, &row_buf);
        }
    }
    let (bytes, bits) = bw.finish();
    Strip {
        bytes,
        bits,
        adler: adler.finish(),
        raw_len,
    }
}

/// Exact RFC 1950 `adler32_combine` (`adler32(A || B)` from `adler32(A)`,
/// `adler32(B)`, and `B.len()`).
fn adler32_combine(adler1: u32, adler2: u32, len2: usize) -> u32 {
    const MOD: u64 = 65_521;
    let rem = (len2 as u64) % MOD;
    let mut sum1 = u64::from(adler1 & 0xffff);
    let mut sum2 = (rem * sum1) % MOD;
    sum1 += u64::from(adler2 & 0xffff) + MOD - 1;
    sum2 += u64::from((adler1 >> 16) & 0xffff) + u64::from((adler2 >> 16) & 0xffff) + MOD - rem;
    if sum1 >= MOD {
        sum1 -= MOD;
    }
    if sum1 >= MOD {
        sum1 -= MOD;
    }
    if sum2 >= (MOD << 1) {
        sum2 -= MOD << 1;
    }
    if sum2 >= MOD {
        sum2 -= MOD;
    }
    ((sum2 << 16) | sum1) as u32
}

/// Copies `src_bits` bits from `src` into `dst` starting at bit offset
/// `start_bit`, OR'ing into the initial boundary byte (`dst` past `start_bit`
/// must be zeroed).
fn splice_bits(dst: &mut [u8], start_bit: u64, src: &[u8], src_bits: u64) {
    if src_bits == 0 {
        return;
    }
    let used = src_bits.div_ceil(8) as usize;
    let byte_off = (start_bit >> 3) as usize;
    let shift = (start_bit & 7) as u32;
    if shift == 0 {
        dst[byte_off..byte_off + used].copy_from_slice(&src[..used]);
        return;
    }
    let rshift = 64 - shift;
    dst[byte_off] |= src[0] << shift;
    let mut carry = u64::from(src[0]) >> (8 - shift);
    let mut di = byte_off + 1;
    let (words, tail) = src[1..used].as_chunks::<8>();
    for &chunk in words {
        let w = u64::from_le_bytes(chunk);
        dst[di..di + 8].copy_from_slice(&(carry | (w << shift)).to_le_bytes());
        carry = w >> rshift;
        di += 8;
    }
    for &b in tail {
        let v = (carry as u8) | (b << shift);
        dst[di] = v;
        carry = u64::from(b) >> (8 - shift);
        di += 1;
    }
    if carry != 0 && di < dst.len() {
        dst[di] |= carry as u8;
    }
}

fn crc32_parallel(data: &[u8]) -> u32 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let threads = crate::render::native_threads(data.len(), 256 * 1024);
        if threads > 1 {
            let chunk_len = data.len().div_ceil(threads);
            let chunks: Vec<&[u8]> = data.chunks(chunk_len).collect();
            let parts = crate::render::parallel_map(&chunks, threads, |&chunk| {
                (crc32fast::hash(chunk), chunk.len() as u64)
            });
            let mut h = crc32fast::Hasher::new();
            for (crc, len) in parts {
                h.combine(&crc32fast::Hasher::new_with_initial_len(crc, len));
            }
            return h.finalize();
        }
    }
    crc32fast::hash(data)
}

fn encode_fast_rgba(p: &Pixmap) -> Vec<u8> {
    let w = p.width;
    let h = p.height as usize;
    let stride = w as usize * 4;
    let raw_total = h * (stride + 1);
    let stored_size = (raw_total.saturating_sub(1) / u16::MAX as usize + 1) * 5 + raw_total + 6;

    let strips: Vec<Strip> = {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let threads = crate::render::native_threads(p.rgba.len(), 64 * 1024)
                .min(h / 4)
                .max(1);
            if threads > 1 {
                // Over-partition into finer strips so dynamic scheduling keeps
                // hybrid P+E cores balanced without stalling on one slow core.
                let n_strips = (threads * 3).min(h / 4).max(threads);
                let strip_rows = h.div_ceil(n_strips);
                let slices: Vec<&[u8]> = p.rgba.chunks(strip_rows * stride).collect();
                crate::render::parallel_map(&slices, threads, |&rows| encode_strip(rows, stride))
            } else {
                vec![encode_strip(&p.rgba, stride)]
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            vec![encode_strip(&p.rgba, stride)]
        }
    };

    let eob_code = u64::from(HUFFMAN_CODES[256]);
    let eob_len = HUFFMAN_LENGTHS[256];
    let mut bit_cursor = HEADER_BITS;
    let mut adler = 1u32;
    for s in &strips {
        bit_cursor += s.bits;
        adler = adler32_combine(adler, s.adler, s.raw_len);
    }
    let eob_bit = bit_cursor;
    let total_bits = eob_bit + u64::from(eob_len);
    let deflate_bytes = total_bits.div_ceil(8) as usize;
    let idat_len = deflate_bytes + 4;
    if idat_len > stored_size {
        return encode(p, png::Compression::NoCompression, png::Filter::NoFilter);
    }

    // PNG signature (8) + IHDR (25) + IDAT header (8) + payload + CRC (4) + IEND (12).
    const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
    let idat_start = 8 + 25;
    let payload_start = idat_start + 8;
    let total_len = payload_start + idat_len + 4 + 12;
    let mut out = vec![0u8; total_len];

    out[0..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    out[8..12].copy_from_slice(&13u32.to_be_bytes());
    out[12..16].copy_from_slice(b"IHDR");
    out[16..20].copy_from_slice(&w.to_be_bytes());
    out[20..24].copy_from_slice(&p.height.to_be_bytes());
    out[24] = 8; // bit depth
    out[25] = 6; // RGBA
    let ihdr_crc = crc32fast::hash(&out[12..29]);
    out[29..33].copy_from_slice(&ihdr_crc.to_be_bytes());

    out[idat_start..idat_start + 4].copy_from_slice(&(idat_len as u32).to_be_bytes());
    out[idat_start + 4..payload_start].copy_from_slice(b"IDAT");
    {
        let payload = &mut out[payload_start..payload_start + idat_len];
        payload[..54].copy_from_slice(&HEADER);
        let mut cursor = HEADER_BITS;
        for s in &strips {
            splice_bits(payload, cursor, &s.bytes, s.bits);
            cursor += s.bits;
        }
        let eob_bytes = eob_code.to_le_bytes();
        splice_bits(payload, eob_bit, &eob_bytes, u64::from(eob_len));
        payload[deflate_bytes..deflate_bytes + 4].copy_from_slice(&adler.to_be_bytes());
    }

    let idat_crc = crc32_parallel(&out[idat_start + 4..payload_start + idat_len]);
    let crc_pos = payload_start + idat_len;
    out[crc_pos..crc_pos + 4].copy_from_slice(&idat_crc.to_be_bytes());
    out[crc_pos + 4..crc_pos + 16].copy_from_slice(&IEND);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::{decode_image, Limits};

    fn round_trip(w: u32, h: u32, rgba: Vec<u8>) {
        let pm = Pixmap {
            width: w,
            height: h,
            rgba: rgba.clone(),
        };
        let encoded = encode_png(&pm);
        assert!(encoded.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = decode_image(&encoded, &Limits::default()).expect("valid png");
        assert_eq!((decoded.width, decoded.height), (w, h));
        assert_eq!(decoded.rgba, rgba);
    }

    #[test]
    fn fast_png_round_trips_edge_and_large_images() {
        round_trip(1, 1, vec![12, 34, 56, 255]);
        round_trip(3, 5, (0..60u8).collect());
        // Flat image (long zero runs after Sub filter).
        round_trip(257, 130, [255, 255, 255, 255].repeat(257 * 130));
        // High-entropy random-like image (exercises stored-block fallback if needed).
        let mut x = 0x1234_5678u32;
        let noisy: Vec<u8> = (0..199 * 101 * 4)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        round_trip(199, 101, noisy);
        // Large enough to trigger multi-strip parallel encode + parallel CRC32.
        let large: Vec<u8> = (0..512 * 300)
            .flat_map(|i| {
                [
                    (i % 251) as u8,
                    ((i / 7) % 251) as u8,
                    ((i * 3) % 251) as u8,
                    255,
                ]
            })
            .collect();
        round_trip(512, 300, large);
    }

    #[test]
    fn adler32_combine_matches_whole_stream() {
        let a: Vec<u8> = (0..70_000).map(|i| (i * 31 + 7) as u8).collect();
        let b: Vec<u8> = (0..50_123).map(|i| (i * 17 + 3) as u8).collect();
        let mut whole = a.clone();
        whole.extend_from_slice(&b);
        let mut ha = simd_adler32::Adler32::new();
        ha.write(&a);
        let mut hb = simd_adler32::Adler32::new();
        hb.write(&b);
        let mut hw = simd_adler32::Adler32::new();
        hw.write(&whole);
        assert_eq!(
            adler32_combine(ha.finish(), hb.finish(), b.len()),
            hw.finish()
        );
    }

    #[test]
    fn parallel_strips_match_single_strip_byte_for_byte() {
        let w = 640usize;
        let h = 256usize;
        let stride = w * 4;
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                if (i / w).is_multiple_of(5) {
                    [20, 40, 60, 255]
                } else {
                    [
                        (i % 199) as u8,
                        ((i * 5) % 211) as u8,
                        ((i / 3) % 223) as u8,
                        255,
                    ]
                }
            })
            .collect();
        let single = encode_strip(&rgba, stride);
        let parts: Vec<Strip> = rgba
            .chunks(17 * stride)
            .map(|c| encode_strip(c, stride))
            .collect();
        let total_bits: u64 = parts.iter().map(|s| s.bits).sum();
        assert_eq!(total_bits, single.bits);
        let mut merged = vec![0u8; (total_bits.div_ceil(8)) as usize];
        let mut cursor = 0u64;
        let mut adler = 1u32;
        for s in &parts {
            splice_bits(&mut merged, cursor, &s.bytes, s.bits);
            cursor += s.bits;
            adler = adler32_combine(adler, s.adler, s.raw_len);
        }
        assert_eq!(adler, single.adler);
        assert_eq!(merged, single.bytes);
    }
}
