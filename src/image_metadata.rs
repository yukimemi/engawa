//! Filters attachment containers without decoding or re-encoding their image data.

pub(crate) fn strip(mime: &str, bytes: Vec<u8>) -> Option<Vec<u8>> {
    let mut file = Filter {
        bytes,
        read: 0,
        written: 0,
    };
    match mime {
        "image/png" => png(&mut file)?,
        "image/jpeg" => jpeg(&mut file)?,
        "image/gif" => gif(&mut file)?,
        "image/webp" => webp(&mut file)?,
        _ => return None,
    }
    if !file.rest().is_empty() {
        return None;
    }
    file.bytes.truncate(file.written);
    Some(file.bytes)
}

struct Filter {
    bytes: Vec<u8>,
    read: usize,
    written: usize,
}

impl Filter {
    fn rest(&self) -> &[u8] {
        &self.bytes[self.read..]
    }

    // The parser supplies a length already bounded by rest().
    fn consume(&mut self, len: usize, keep: bool) {
        let end = self.read + len;
        if keep {
            if self.read != self.written {
                self.bytes.copy_within(self.read..end, self.written);
            }
            self.written += len;
        }
        self.read = end;
    }
}

fn le32(bytes: &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize)
}

fn be32(bytes: &[u8]) -> Option<usize> {
    Some(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize)
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ if crc & 1 == 0 { 0 } else { 0xedb8_8320 };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, byte| {
        (crc >> 8) ^ CRC_TABLE[((crc as u8) ^ byte) as usize]
    })
}

fn png(file: &mut Filter) -> Option<()> {
    file.rest().strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    file.consume(8, true);
    let (mut colour, mut palette, mut idat, mut after_idat) = (None, false, false, false);
    let mut default_data = false;
    let (mut frames, mut frame_count, mut sequence, mut frame_data) = (None, 0, 0, false);
    let mut default_is_frame = false;
    loop {
        let bytes = file.rest();
        let size = be32(bytes)?;
        let kind = bytes.get(4..8)?;
        if !kind.iter().all(u8::is_ascii_alphabetic) || kind[2].is_ascii_lowercase() {
            return None;
        }
        let end = 8usize.checked_add(size)?;
        let data = bytes.get(8..end)?;
        if crc32(bytes.get(4..end)?) != be32(bytes.get(end..)?)? as u32 {
            return None;
        }
        if colour.is_none() && kind != b"IHDR" {
            return None;
        }
        after_idat |= idat && kind != b"IDAT";
        let keep = match kind {
            b"IHDR" if colour.is_none() && size == 13 => {
                if !matches!(
                    (data[9], data[8]),
                    (0 | 3, 1 | 2 | 4 | 8) | (0 | 2 | 4 | 6, 8 | 16)
                ) || data[10..12] != [0; 2]
                    || data[12] > 1
                {
                    return None;
                }
                colour = Some(data[9]);
                true
            }
            b"PLTE" if !palette && !idat && (1..=768).contains(&size) && size.is_multiple_of(3) => {
                palette = true;
                true
            }
            b"IDAT" if !after_idat && (colour != Some(3) || palette) => {
                idat = true;
                default_data |= !data.is_empty();
                frame_data = default_data;
                true
            }
            b"IEND" if default_data && size == 0 => {
                if frames.is_some_and(|n| n != frame_count || !frame_data) {
                    return None;
                }
                file.consume(end + 4, true);
                return Some(());
            }
            b"acTL" if frames.is_none() && !idat && size == 8 => {
                let count = be32(data)?;
                if count == 0 {
                    return None;
                }
                frames = Some(count);
                true
            }
            b"fcTL" if frames.is_some() && size == 26 && (frame_count == 0 || frame_data) => {
                if be32(data)? != sequence {
                    return None;
                }
                sequence += 1;
                frame_count += 1;
                frame_data = false;
                default_is_frame |= !idat;
                true
            }
            b"fdAT" if idat && frame_count > usize::from(default_is_frame) && size >= 4 => {
                if be32(data)? != sequence {
                    return None;
                }
                sequence += 1;
                frame_data |= size > 4;
                true
            }
            // Colour, sample precision, transparency and compositing information.
            b"cHRM" if size == 32 => true,
            b"gAMA" | b"cICP" if size == 4 => true,
            b"iCCP" if size >= 3 => true,
            b"sBIT"
                if size
                    == match colour? {
                        0 => 1,
                        2 | 3 => 3,
                        4 => 2,
                        _ => 4,
                    } =>
            {
                true
            }
            b"sRGB" if size == 1 => true,
            b"tRNS"
                if !idat
                    && match colour? {
                        0 => size == 2,
                        2 => size == 6,
                        3 => palette && (1..=256).contains(&size),
                        _ => false,
                    } =>
            {
                true
            }
            b"bKGD"
                if size
                    == match colour? {
                        0 | 4 => 2,
                        3 => 1,
                        _ => 6,
                    } =>
            {
                true
            }
            b"mDCV" if size == 24 => true,
            b"cLLI" if size == 8 => true,
            b"acTL" | b"fcTL" | b"fdAT" | b"cHRM" | b"gAMA" | b"iCCP" | b"sBIT" | b"sRGB"
            | b"tRNS" | b"bKGD" | b"cICP" | b"mDCV" | b"cLLI" => return None,
            _ if kind[0].is_ascii_uppercase() => return None,
            _ => false,
        };
        file.consume(end + 4, keep);
    }
}

fn jpeg(file: &mut Filter) -> Option<()> {
    file.rest().strip_prefix(b"\xff\xd8")?;
    file.consume(2, true);
    let (mut frame, mut scan) = (false, false);
    loop {
        let bytes = file.rest();
        let prefix = bytes.iter().take_while(|&&b| b == 0xff).count();
        if prefix == 0 {
            return None;
        }
        let kind = *bytes.get(prefix)?;
        if kind == 0xd9 && scan {
            file.consume(prefix + 1, true);
            return Some(());
        }
        let length_at = prefix + 1;
        let size =
            u16::from_be_bytes(bytes.get(length_at..length_at + 2)?.try_into().ok()?) as usize;
        let end = length_at + size;
        let data = bytes.get(length_at + 2..end)?;
        let keep = match kind {
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf if !frame => {
                if data.len() != 6 + 3 * (*data.get(5)? as usize) {
                    return None;
                }
                frame = true;
                true
            }
            0xda if frame => {
                if data.len() != 4 + 2 * (*data.first()? as usize) {
                    return None;
                }
                scan = true;
                true
            }
            0xc4 | 0xcc | 0xdb | 0xdd => true,
            0xe0 if data.starts_with(b"JFIF\0") => {
                let width = *data.get(12)? as usize;
                let height = *data.get(13)? as usize;
                if data.len() != 14 + 3 * width * height {
                    return None;
                }
                if data.len() > 14 {
                    // Keep the JFIF header, but remove the embedded RGB thumbnail.
                    file.consume(length_at + 16, true);
                    let fixed = &mut file.bytes[file.written - 16..file.written];
                    fixed[..2].copy_from_slice(&16u16.to_be_bytes());
                    fixed[14..].fill(0);
                    file.consume(size - 16, false);
                    continue;
                }
                true
            }
            0xe2 if data.starts_with(b"ICC_PROFILE\0") => {
                let sequence = *data.get(12)?;
                let total = *data.get(13)?;
                if sequence == 0 || sequence > total {
                    return None;
                }
                true
            }
            0xee => data.starts_with(b"Adobe") && data.len() == 12,
            0xe0..=0xef | 0xfe => false,
            _ => return None,
        };
        file.consume(end, keep);
        if kind == 0xda {
            file.consume(jpeg_scan_end(file.rest())?, true);
        }
    }
}

fn jpeg_scan_end(bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    loop {
        let marker = at + bytes.get(at..)?.iter().position(|&b| b == 0xff)?;
        at = marker + bytes[marker..].iter().take_while(|&&b| b == 0xff).count();
        match *bytes.get(at)? {
            0x00 if at != marker + 1 => return None,
            0x00 | 0xd0..=0xd7 => at += 1,
            _ => return Some(marker),
        }
    }
}

fn gif_sub_blocks(mut bytes: &[u8]) -> Option<usize> {
    let start = bytes.len();
    loop {
        let (&size, rest) = bytes.split_first()?;
        bytes = rest.get(size as usize..)?;
        if size == 0 {
            return Some(start - bytes.len());
        }
    }
}

fn gif_table_len(flags: u8) -> usize {
    if flags & 0x80 != 0 {
        6 << (flags & 7)
    } else {
        0
    }
}

// Unlike ordinary GIF application data, Adobe XMP is not split into length-prefixed blocks.
// Its fixed trailer ends with the GIF block terminator.
const GIF_XMP_TRAILER: [u8; 258] = {
    let mut magic = [0; 258];
    magic[0] = 1;
    let mut i = 1;
    while i < 257 {
        magic[i] = (256 - i) as u8;
        i += 1;
    }
    magic
};

fn gif_xmp_len(data: &[u8]) -> Option<usize> {
    // Raw XMP has no NUL before the trailer's final two bytes. A sub-block
    // chain also has a NUL terminator, so this probe never scans past that chain.
    let first_zero = data.iter().position(|&byte| byte == 0)?;
    let raw = data.get(..first_zero + 2);
    if let Some(raw) = raw.filter(|raw| raw.ends_with(&GIF_XMP_TRAILER)) {
        return Some(raw.len());
    }
    if data.starts_with(b"<?xpacket") {
        return None;
    }
    gif_sub_blocks(data)
}

fn gif(file: &mut Filter) -> Option<()> {
    let bytes = file.rest();
    if !matches!(bytes.get(..6)?, b"GIF87a" | b"GIF89a") {
        return None;
    }
    let header = 13 + gif_table_len(*bytes.get(10)?);
    bytes.get(..header)?;
    file.consume(header, true);
    let mut image = false;
    loop {
        let bytes = file.rest();
        let (len, keep) = match *bytes.first()? {
            0x3b if image => {
                file.consume(1, true);
                return Some(());
            }
            0x2c => {
                let data = 10 + gif_table_len(*bytes.get(9)?);
                if !matches!(bytes.get(data)?, 2..=8) || *bytes.get(data + 1)? == 0 {
                    return None;
                }
                image = true;
                (data + 1 + gif_sub_blocks(&bytes[data + 1..])?, true)
            }
            0x21 => match *bytes.get(1)? {
                0xf9 if *bytes.get(2)? == 4 && *bytes.get(7)? == 0 => (8, true),
                0x01 if *bytes.get(2)? == 12 => (15 + gif_sub_blocks(bytes.get(15..)?)?, true),
                0xfe => (2 + gif_sub_blocks(bytes.get(2..)?)?, false),
                0xff if *bytes.get(2)? == 11 => {
                    let app = bytes.get(3..14)?;
                    let data = &bytes[14..];
                    match app {
                        b"XMP DataXMP" => (14 + gif_xmp_len(data)?, false),
                        b"NETSCAPE2.0" | b"ANIMEXTS1.0"
                            if matches!(data.get(..5)?, [3, 1, _, _, 0]) =>
                        {
                            (19, true)
                        }
                        b"NETSCAPE2.0" | b"ANIMEXTS1.0" => return None,
                        _ => (14 + gif_sub_blocks(data)?, false),
                    }
                }
                _ => return None,
            },
            _ => return None,
        };
        file.consume(len, keep);
    }
}

fn webp_chunk(bytes: &[u8]) -> Option<(&[u8], &[u8], usize)> {
    let size = le32(bytes.get(4..)?)?;
    let end = 8usize.checked_add(size)?;
    let total = end.checked_add(size % 2)?;
    let raw = bytes.get(..total)?;
    if size % 2 != 0 && raw[end] != 0 {
        return None;
    }
    Some((&raw[..4], &raw[8..end], total))
}

// An image consists of an optional alpha chunk followed by exactly one bitstream.
#[derive(Default)]
struct WebpImage {
    alpha: bool,
    pixels: bool,
}

impl WebpImage {
    fn chunk(&mut self, kind: &[u8], data: &[u8]) -> Option<()> {
        if self.pixels {
            return None;
        }
        match kind {
            b"ALPH" if !self.alpha && data.len() >= 2 => self.alpha = true,
            b"VP8 " if data.len() >= 10 && data.get(3..6) == Some(b"\x9d\x01\x2a") => {
                self.pixels = true
            }
            b"VP8L" if !self.alpha && data.len() >= 5 && data[0] == 0x2f => self.pixels = true,
            _ => return None,
        }
        Some(())
    }
}

fn webp_frame(file: &mut Filter, size: usize) -> Option<()> {
    const HEADER: usize = 8 + 16; // RIFF chunk header and ANMF frame header.
    if size < 16 || file.rest()[HEADER - 1] & !3 != 0 {
        return None;
    }
    let end = file.read + 8 + size;
    let start = file.written;
    file.consume(HEADER, true);
    let mut image = WebpImage::default();
    while file.read < end {
        let (kind, payload, total) = webp_chunk(&file.bytes[file.read..end])?;
        let keep = match kind {
            b"ALPH" | b"VP8 " | b"VP8L" => {
                image.chunk(kind, payload)?;
                true
            }
            b"VP8X" | b"ICCP" | b"ANIM" | b"ANMF" | b"EXIF" | b"XMP " => return None,
            // RFC 9649 allows unknown chunks after the frame's bitstream.
            _ if image.pixels => false,
            _ => return None,
        };
        file.consume(total, keep);
    }
    let size = (file.written - start - 8) as u32;
    file.bytes[start + 4..start + 8].copy_from_slice(&size.to_le_bytes());
    image.pixels.then_some(())
}

fn webp(file: &mut Filter) -> Option<()> {
    let bytes = file.rest();
    if bytes.get(..4)? != b"RIFF"
        || bytes.get(8..12)? != b"WEBP"
        || le32(bytes.get(4..)?)? != bytes.len() - 8
    {
        return None;
    }
    file.consume(12, true);
    let (mut flags, mut icc, mut animation, mut frame) = (None, false, false, false);
    let mut image = WebpImage::default();
    while !file.rest().is_empty() {
        let (kind, data, total) = webp_chunk(file.rest())?;
        let keep = match kind {
            b"VP8X"
                if file.read == 12
                    && data.len() == 10
                    && data[0] & 0xc1 == 0
                    && data[1..4] == [0; 3] =>
            {
                flags = Some(data[0]);
                true
            }
            b"ICCP"
                if flags.is_some_and(|f| f & 0x20 != 0)
                    && !icc
                    && !animation
                    && !image.alpha
                    && !image.pixels
                    && !data.is_empty() =>
            {
                icc = true;
                true
            }
            b"ANIM" if flags.is_some_and(|f| f & 2 != 0) && !animation && data.len() == 6 => {
                animation = true;
                true
            }
            b"ANMF" if animation => {
                let size = data.len();
                webp_frame(file, size)?;
                frame = true;
                continue;
            }
            b"ALPH" | b"VP8 " | b"VP8L" if flags.unwrap_or(0) & 2 == 0 => {
                if kind == b"ALPH" && flags.unwrap_or(0) & 0x10 == 0 {
                    return None;
                }
                image.chunk(kind, data)?;
                true
            }
            b"VP8X" | b"ICCP" | b"ANIM" | b"ANMF" | b"ALPH" | b"VP8 " | b"VP8L" => return None,
            _ => false,
        };
        file.consume(total, keep);
    }
    if !(image.pixels || frame) || flags.is_some_and(|f| (f & 0x20 != 0) != icc) {
        return None;
    }
    let size = (file.written - 8) as u32;
    file.bytes[4..8].copy_from_slice(&size.to_le_bytes());
    if let Some(flags) = flags {
        file.bytes[20] = flags & !(0x08 | 0x04);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
    use std::io::Cursor;

    fn encoded(format: ImageFormat) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3, 2)
            .write_to(&mut output, format)
            .unwrap();
        output.into_inner()
    }

    #[test]
    fn jpeg_metadata_removal_clears_exif_orientation_without_changing_pixels() {
        let clean = encoded(ImageFormat::Jpeg);
        let mut tagged = clean.clone();
        tagged.splice(
            2..2,
            *b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\
            \0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0",
        );
        let orientation = |bytes: &[u8]| {
            ImageReader::with_format(Cursor::new(bytes), ImageFormat::Jpeg)
                .into_decoder()
                .unwrap()
                .orientation()
                .unwrap()
        };
        let pixels = image::load_from_memory(&tagged).unwrap();
        assert_eq!(orientation(&tagged), Orientation::Rotate90);
        let stripped = strip("image/jpeg", tagged).unwrap();
        assert_eq!(orientation(&stripped), Orientation::NoTransforms);
        assert_eq!(image::load_from_memory(&stripped).unwrap(), pixels);
        assert_eq!(stripped, clean);
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = (data.len() as u32).to_be_bytes().to_vec();
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        chunk.extend_from_slice(&crc32(&chunk[4..]).to_be_bytes());
        chunk
    }

    #[test]
    fn png_metadata_removal_requires_nonempty_data_for_default_image_and_frames() {
        let mut png = encoded(ImageFormat::Png);
        let iend = png.len() - 12;
        let mut empty = png[..33].to_vec();
        empty.extend(png_chunk(b"tEXt", b"Comment\0private"));
        empty.extend(png_chunk(b"IDAT", b""));
        empty.extend_from_slice(&png[iend..]);
        assert_eq!(strip("image/png", empty), None);

        // An empty IDAT alongside a nonempty one is legal.
        png.splice(33..33, png_chunk(b"IDAT", b""));
        assert_eq!(strip("image/png", png.clone()), Some(png.clone()));

        png.splice(33..33, png_chunk(b"acTL", b"\0\0\0\x01\0\0\0\0"));
        let mut control = [0; 26];
        control[7] = 3;
        control[11] = 2;
        let iend = png.len() - 12;
        png.splice(
            iend..iend,
            png_chunk(b"fcTL", &control)
                .into_iter()
                .chain(png_chunk(b"fdAT", b"\0\0\0\x01")),
        );
        assert_eq!(strip("image/png", png), None);
    }

    #[test]
    fn png_metadata_removal_retains_hdr_chunks() {
        let mut png = encoded(ImageFormat::Png);
        for (kind, data) in [(b"mDCV", &[0; 24][..]), (b"cLLI", &[0; 8][..])] {
            png.splice(33..33, png_chunk(kind, data));
        }
        assert_eq!(strip("image/png", png.clone()), Some(png));
    }

    #[test]
    fn jpeg_metadata_removal_validates_icc_segment_numbers_and_scan_stuffing() {
        let jpeg = encoded(ImageFormat::Jpeg);
        for (sequence, total) in [(1, 1), (0, 1), (1, 0), (2, 1)] {
            let mut tagged = jpeg.clone();
            let mut segment = *b"\xff\xe2\x00\x11ICC_PROFILE\0\0\0*";
            segment[16..18].copy_from_slice(&[sequence, total]);
            tagged.splice(2..2, segment);
            let valid = (sequence, total) == (1, 1);
            assert_eq!(strip("image/jpeg", tagged.clone()), valid.then_some(tagged));
        }
        let mut malformed = jpeg;
        let end = malformed.len() - 2;
        malformed.splice(end..end, [0xff, 0xff, 0x00]);
        assert_eq!(strip("image/jpeg", malformed), None);
    }

    #[test]
    fn gif_metadata_removal_handles_many_xmp_sub_blocks_before_raw_xmp() {
        let clean = encoded(ImageFormat::Gif);
        let mut tagged = clean[..clean.len() - 1].to_vec();
        for _ in 0..4096 {
            tagged.extend_from_slice(b"\x21\xff\x0bXMP DataXMP\x06<xmp/>\0");
        }
        let mut sub_blocks_only = tagged.clone();
        sub_blocks_only.push(0x3b);
        assert_eq!(strip("image/gif", sub_blocks_only), Some(clean.clone()));
        tagged.extend_from_slice(b"\x21\xff\x0bXMP DataXMP<xmp/>");
        tagged.extend_from_slice(&GIF_XMP_TRAILER);
        tagged.push(0x3b);
        assert_eq!(strip("image/gif", tagged), Some(clean));
    }

    #[test]
    fn gif_metadata_removal_accepts_xmp_sub_blocks_but_rejects_nul_in_raw_xmp() {
        let clean = encoded(ImageFormat::Gif);
        let mut tagged = clean[..clean.len() - 1].to_vec();
        tagged.extend_from_slice(b"\x21\xff\x0bXMP DataXMP\x06<xmp/>\0\x3b");
        assert_eq!(strip("image/gif", tagged), Some(clean.clone()));

        let mut malformed = clean[..clean.len() - 1].to_vec();
        malformed.extend_from_slice(b"\x21\xff\x0bXMP DataXMP<?xpacket\0<xmp/>");
        malformed.extend_from_slice(&GIF_XMP_TRAILER);
        malformed.push(0x3b);
        assert_eq!(strip("image/gif", malformed), None);
    }
}
