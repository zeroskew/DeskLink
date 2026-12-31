//! Pictures on the clipboard: Linux programs use PNG, Windows programs want
//! a DIB (`BITMAPINFOHEADER` and pixels).

/// Larger pictures are refused (a broken header mustn't take all memory).
const MAX_PIXELS: usize = 200_000_000;

/// Width, height, RGBA pixels.
pub type Rgba = (u32, u32, Vec<u8>);

pub fn decode_png(data: &[u8]) -> Result<Rgba, String> {
    let err = |e: png::DecodingError| e.to_string();
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().map_err(err)?;
    let (w, h) = (reader.info().width, reader.info().height);
    let size = reader.output_buffer_size().filter(|s| *s <= MAX_PIXELS * 4).ok_or("the picture is too large")?;
    let mut buf = vec![0; size];
    let info = reader.next_frame(&mut buf).map_err(err)?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        c => return Err(format!("unexpected PNG colors {c:?}")),
    };
    Ok((w, h, rgba))
}

pub fn encode_png((w, h, rgba): &Rgba) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, *w, *h);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.write_header().and_then(|mut w| w.write_image_data(rgba)).map_err(|e| e.to_string())?;
    Ok(out)
}

/// 32 bits per pixel, bottom row first, as every Windows program reads it.
/// Transparent parts become white: most programs ignore a DIB's alpha.
pub fn encode_dib((w, h, rgba): &Rgba) -> Vec<u8> {
    let size = rgba.len() as u32;
    let mut out = Vec::with_capacity(40 + rgba.len());
    out.extend(40u32.to_le_bytes());
    out.extend((*w as i32).to_le_bytes());
    out.extend((*h as i32).to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(32u16.to_le_bytes());
    out.extend(0u32.to_le_bytes()); // BI_RGB
    out.extend(size.to_le_bytes());
    out.extend([0; 16]);
    for row in rgba.chunks_exact(*w as usize * 4).rev() {
        for p in row.chunks_exact(4) {
            let on_white = |c: u8| ((c as u32 * p[3] as u32 + 255 * (255 - p[3] as u32) + 127) / 255) as u8;
            out.extend([on_white(p[2]), on_white(p[1]), on_white(p[0]), 255]);
        }
    }
    out
}

/// 16, 24 and 32 bit DIBs, and those with a palette.
pub fn decode_dib(d: &[u8]) -> Result<Rgba, String> {
    let u16_at = |o: usize| d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).ok_or("cut off");
    let u32_at = |o: usize| d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok_or("cut off");
    let header = u32_at(0)? as usize;
    let (w, h) = (u32_at(4)? as i32, u32_at(8)? as i32);
    let (bits, compression) = (u16_at(14)? as usize, u32_at(16)?);
    let (width, height) = (w as usize, h.unsigned_abs() as usize);
    if header < 40 || w <= 0 || h == 0 || width.checked_mul(height).is_none_or(|n| n > MAX_PIXELS) {
        return Err("not a picture".into());
    }
    let mut at = header;
    // Which bits are red, green, blue, alpha.
    let masks = match (compression, bits) {
        (0, 16) => [0x7C00, 0x03E0, 0x001F, 0],
        (0, _) => [0xFF_0000, 0xFF00, 0xFF, 0],
        (3 | 6, 16 | 32) => {
            // Inside the header in its newer versions, behind it otherwise.
            let m = [u32_at(40)?, u32_at(44)?, u32_at(48)?];
            let alpha = if header >= 56 || compression == 6 { u32_at(52)? } else { 0 };
            if header == 40 {
                at += if compression == 6 { 16 } else { 12 };
            }
            [m[0], m[1], m[2], alpha]
        }
        _ => return Err(format!("unsupported DIB (compression {compression}, {bits} bits)")),
    };
    let mut palette = Vec::new();
    if bits <= 8 {
        let used = u32_at(32)? as usize;
        let count = if used == 0 { 1 << bits } else { used.min(256) };
        for i in 0..count {
            palette.push(u32_at(at + i * 4)?);
        }
        at += count * 4;
    } else if matches!(bits, 24 | 32 | 16) {
        at += (u32_at(32)? as usize).min(256) * 4; // color hints, unused
    } else {
        return Err(format!("unsupported DIB ({bits} bits)"));
    }
    let channel = |v: u32, mask: u32| {
        if mask == 0 {
            return 255;
        }
        let max = mask >> mask.trailing_zeros();
        (((v & mask) >> mask.trailing_zeros()) as u64 * 255 / max as u64) as u8
    };
    let stride = (width * bits).div_ceil(32) * 4;
    let pixels = d.get(at..at + stride * height).ok_or("cut off")?;
    let mut out = vec![0; width * height * 4];
    let mut any_alpha = false;
    for (y, to) in out.chunks_exact_mut(width * 4).enumerate() {
        let row = &pixels[if h > 0 { height - 1 - y } else { y } * stride..][..stride];
        for (x, to) in to.chunks_exact_mut(4).enumerate() {
            let v = match bits {
                32 => u32::from_le_bytes([row[x * 4], row[x * 4 + 1], row[x * 4 + 2], row[x * 4 + 3]]),
                24 => u32::from_le_bytes([row[x * 3], row[x * 3 + 1], row[x * 3 + 2], 0]),
                16 => u16::from_le_bytes([row[x * 2], row[x * 2 + 1]]) as u32,
                _ => {
                    let i = row[x * bits / 8] >> (8 - bits - x * bits % 8) & ((1u16 << bits) - 1) as u8;
                    palette.get(i as usize).copied().unwrap_or(0)
                }
            };
            let a = channel(v, masks[3]);
            any_alpha |= masks[3] != 0 && a != 0;
            to.copy_from_slice(&[channel(v, masks[0]), channel(v, masks[1]), channel(v, masks[2]), a]);
        }
    }
    // Programs often leave the alpha at zero: that means opaque.
    if masks[3] != 0 && !any_alpha {
        out.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    Ok((width as u32, height as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Rgba {
        // Three wide: rows of other depths need padding.
        (3, 2, (0..6u8).flat_map(|i| [i * 40, 255 - i * 40, i, 255]).collect())
    }

    #[test]
    fn png_and_dib_round_trip() {
        let s = sample();
        assert_eq!(decode_png(&encode_png(&s).unwrap()).unwrap(), s);
        assert_eq!(decode_dib(&encode_dib(&s)).unwrap(), s);
    }

    #[test]
    fn transparent_becomes_white() {
        assert_eq!(decode_dib(&encode_dib(&(1, 1, vec![10, 20, 30, 0]))).unwrap().2, [255, 255, 255, 255]);
    }

    fn header(w: i32, h: i32, bits: u16, compression: u32, colors: u32) -> Vec<u8> {
        let mut d = Vec::new();
        for v in [40, w as u32, h as u32, 1 | (bits as u32) << 16, compression, 0, 0, 0, colors, 0] {
            d.extend(v.to_le_bytes());
        }
        d
    }

    #[test]
    fn other_kinds_of_dib() {
        // 24 bit, top row first, padded.
        let mut d = header(1, -2, 24, 0, 0);
        d.extend([1, 2, 3, 0, 4, 5, 6, 0]);
        assert_eq!(decode_dib(&d).unwrap(), (1, 2, vec![3, 2, 1, 255, 6, 5, 4, 255]));
        // 32 bit with masks behind the header.
        let mut d = header(1, 1, 32, 3, 0);
        for v in [0xFFu32, 0xFF00, 0xFF_0000, 0x00_0A_0B_0C] {
            d.extend(v.to_le_bytes());
        }
        assert_eq!(decode_dib(&d).unwrap().2, [0x0C, 0x0B, 0x0A, 255]);
        // 1 bit with a palette.
        let mut d = header(2, 1, 1, 0, 2);
        d.extend([0, 0, 0, 0, 255, 255, 255, 0]);
        d.extend([0b0100_0000, 0, 0, 0]);
        assert_eq!(decode_dib(&d).unwrap().2, [0, 0, 0, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn broken_dibs_are_refused() {
        let good = encode_dib(&sample());
        for n in 0..good.len() {
            assert!(decode_dib(&good[..n]).is_err());
        }
        assert!(decode_dib(&header(i32::MAX, i32::MAX, 32, 0, 0)).is_err());
    }
}
