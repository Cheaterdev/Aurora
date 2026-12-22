//! The width and height written in the header of a raster image, so a page
//! can tell whether a picture is square without decoding it.

pub fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let found = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        (bytes.get(12..16)? == b"IHDR").then_some(())?;
        (be32(bytes, 16)?, be32(bytes, 20)?)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        (le(bytes, 6, 2)?, le(bytes, 8, 2)?)
    } else if bytes.starts_with(b"\xff\xd8") {
        jpeg(bytes)?
    } else if bytes.starts_with(b"BM") {
        bmp(bytes)?
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        webp(bytes)?
    } else if bytes.get(4..8)? == b"ftyp" {
        avif(bytes)?
    } else {
        return None;
    };
    (found.0 > 0 && found.1 > 0).then_some(found)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// A little-endian number of `len` bytes, at most four.
fn le(bytes: &[u8], at: usize, len: usize) -> Option<u32> {
    let part = bytes.get(at..at + len)?;
    Some(part.iter().rev().fold(0, |n, b| (n << 8) | u32::from(*b)))
}

fn jpeg(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        (*bytes.get(at)? == 0xff).then_some(())?;
        let marker = *bytes.get(at + 1)?;
        match marker {
            // A fill byte before a marker.
            0xff => at += 1,
            // Markers without a length.
            0x01 | 0xd0..=0xd8 => at += 2,
            // Start of frame; C4, C8 and CC share the range but are not.
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let side = |from: usize| {
                    Some(u32::from(u16::from_be_bytes(
                        bytes.get(from..from + 2)?.try_into().ok()?,
                    )))
                };
                return Some((side(at + 7)?, side(at + 5)?));
            }
            _ => {
                let length = bytes.get(at + 2..at + 4)?;
                at += 2 + usize::from(u16::from_be_bytes(length.try_into().ok()?));
            }
        }
    }
}

fn bmp(bytes: &[u8]) -> Option<(u32, u32)> {
    if le(bytes, 14, 4)? == 12 {
        return Some((le(bytes, 18, 2)?, le(bytes, 20, 2)?));
    }
    // A negative height means the rows run from the top.
    let side = |at| le(bytes, at, 4).map(|n| (n as i32).unsigned_abs());
    Some((side(18)?, side(22)?))
}

fn webp(bytes: &[u8]) -> Option<(u32, u32)> {
    match bytes.get(12..16)? {
        b"VP8X" => Some((le(bytes, 24, 3)? + 1, le(bytes, 27, 3)? + 1)),
        b"VP8 " => {
            (bytes.get(23..26)? == [0x9d, 0x01, 0x2a]).then_some(())?;
            Some((le(bytes, 26, 2)? & 0x3fff, le(bytes, 28, 2)? & 0x3fff))
        }
        b"VP8L" => {
            (*bytes.get(20)? == 0x2f).then_some(())?;
            let bits = le(bytes, 21, 4)?;
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        _ => None,
    }
}

/// The largest `ispe` property: a file may also carry a thumbnail's.
fn avif(bytes: &[u8]) -> Option<(u32, u32)> {
    bytes
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"ispe")
        .filter_map(|(at, _)| Some((be32(bytes, at + 8)?, be32(bytes, at + 12)?)))
        .max_by_key(|(w, h)| u64::from(*w) * u64::from(*h))
}

#[cfg(test)]
mod tests {
    use super::dimensions;

    #[test]
    fn reads_each_format_and_refuses_the_rest() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x20\0\0\0\x10";
        assert_eq!(dimensions(png), Some((32, 16)));
        assert_eq!(dimensions(b"GIF89a\x20\x00\x10\x00"), Some((32, 16)));
        let jpeg = b"\xff\xd8\xff\xe0\x00\x04ab\xff\xc0\x00\x11\x08\x00\x10\x00\x20";
        assert_eq!(dimensions(jpeg), Some((32, 16)));
        let mut bmp = b"BM".to_vec();
        bmp.resize(14, 0);
        for n in [40_i32, 32, -16] {
            bmp.extend(n.to_le_bytes());
        }
        assert_eq!(dimensions(&bmp), Some((32, 16)));
        let webp = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x1f\0\0\x0f\0\0";
        assert_eq!(dimensions(webp), Some((32, 16)));
        let lossless = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f\x1f\xc0\x03\x00";
        assert_eq!(dimensions(lossless), Some((32, 16)));
        let avif = b"\0\0\0\x14ftypavif\0\0\0\x14ispe\0\0\0\0\0\0\0\x20\0\0\0\x10";
        assert_eq!(dimensions(avif), Some((32, 16)));

        assert_eq!(dimensions(b"not really a png"), None);
        assert_eq!(dimensions(&png[..18]), None);
        assert_eq!(dimensions(b"\xff\xd8\xff\xe0\x00\x00"), None);
        assert_eq!(dimensions(b""), None);
    }
}
