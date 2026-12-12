//! Bounded, dependency-free metadata scans and lazy JPEG/PNG cover extraction.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_TEXT: usize = 8 * 1024;
const MAX_COMMENT_BLOCK: u64 = 256 * 1024;
const MAX_COVER: usize = 8 * 1024 * 1024;
// Bound header work as well as individual allocations on malformed files.
const MAX_ITEMS: usize = 16 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalTags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub has_cover: bool,
}

/// Reads bounded text metadata and picture presence, without reading pictures.
/// Unsupported, missing, and malformed files yield empty or partial metadata.
pub fn read_local_tags(path: &Path) -> LocalTags {
    scan_file(path, false)
        .map(|(tags, _)| tags)
        .unwrap_or_default()
}

/// Reads an embedded JPEG or PNG, with an 8 MiB limit on its stored payload.
/// Front covers are preferred when a picture type is available (ID3 and FLAC).
/// Otherwise the first usable picture wins.
pub fn extract_cover_bytes(path: &Path) -> Option<Vec<u8>> {
    scan_file(path, true)?.1
}

struct Input<R> {
    reader: R,
    pos: u64,
    len: u64,
    items_left: usize,
}

impl<R: Read + Seek> Input<R> {
    fn new(mut reader: R) -> Option<Self> {
        let len = reader.seek(SeekFrom::End(0)).ok()?;
        reader.seek(SeekFrom::Start(0)).ok()?;
        Some(Self {
            reader,
            pos: 0,
            len,
            items_left: MAX_ITEMS,
        })
    }

    fn item(&mut self) -> Option<()> {
        self.items_left = self.items_left.checked_sub(1)?;
        Some(())
    }

    fn read_into(&mut self, bytes: &mut [u8], end: u64) -> Option<()> {
        let next = self.pos.checked_add(bytes.len() as u64)?;
        if next > end || end > self.len {
            return None;
        }
        self.reader.read_exact(bytes).ok()?;
        self.pos = next;
        Some(())
    }

    fn array<const N: usize>(&mut self, end: u64) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        self.read_into(&mut bytes, end)?;
        Some(bytes)
    }

    fn bytes(&mut self, count: usize, end: u64) -> Option<Vec<u8>> {
        if (count as u64) > end.checked_sub(self.pos)? || end > self.len {
            return None;
        }
        let mut bytes = vec![0; count];
        self.read_into(&mut bytes, end)?;
        Some(bytes)
    }

    fn seek_to(&mut self, pos: u64) -> Option<()> {
        if pos > self.len {
            return None;
        }
        let seek = if pos >= self.pos {
            i64::try_from(pos - self.pos)
                .map(SeekFrom::Current)
                .unwrap_or(SeekFrom::Start(pos))
        } else {
            SeekFrom::Start(pos)
        };
        self.pos = self.reader.seek(seek).ok()?;
        (self.pos == pos).then_some(())
    }

    fn end_after(&self, count: u64, end: u64) -> Option<u64> {
        let next = self.pos.checked_add(count)?;
        (next <= end && end <= self.len).then_some(next)
    }

    fn skip(&mut self, count: u64, end: u64) -> Option<()> {
        self.seek_to(self.end_after(count, end)?)
    }
}

#[derive(Clone, Copy)]
enum Format {
    Id3,
    Flac,
    Mp4,
}

fn detect_format<R: Read + Seek>(input: &mut Input<R>, path: &Path) -> Option<Format> {
    // Read only the common signatures; an ID3 picture can start just after its
    // frame header, so do not prefetch a large generic audio header.
    let mut magic = [0; 8];
    let count = input.len.min(magic.len() as u64) as usize;
    input.read_into(&mut magic[..count], input.len)?;
    input.seek_to(0)?;
    if magic[..count].starts_with(b"ID3") {
        return Some(Format::Id3);
    }
    if magic[..count].starts_with(b"fLaC") {
        return Some(Format::Flac);
    }
    if count == 8
        && matches!(
            &magic[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide"
        )
    {
        return Some(Format::Mp4);
    }
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("mp3") {
        Some(Format::Id3)
    } else if ext.eq_ignore_ascii_case("flac") {
        Some(Format::Flac)
    } else if ext.eq_ignore_ascii_case("m4a") || ext.eq_ignore_ascii_case("mp4") {
        Some(Format::Mp4)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
struct Cover {
    start: u64,
    end: u64,
    unsync: bool,
    front: bool,
}

#[derive(Default)]
struct Parsed {
    tags: LocalTags,
    album_artist: Option<String>,
    cover: Option<Cover>,
}

fn scan_file(path: &Path, want_cover: bool) -> Option<(LocalTags, Option<Vec<u8>>)> {
    let mut input = Input::new(File::open(path).ok()?)?;
    let format = detect_format(&mut input, path)?;
    let parsed = scan(&mut input, format, want_cover);
    let cover = if want_cover {
        parsed.cover.and_then(|cover| read_cover(&mut input, cover))
    } else {
        None
    };
    Some((parsed.tags, cover))
}

fn scan<R: Read + Seek>(input: &mut Input<R>, format: Format, want_cover: bool) -> Parsed {
    let mut parsed = Parsed::default();
    // Preserve successfully read fields when a subsequent header is corrupt.
    match format {
        Format::Id3 => {
            let _ = scan_id3(input, &mut parsed, want_cover);
        }
        Format::Flac => {
            let _ = scan_flac(input, &mut parsed, want_cover);
        }
        Format::Mp4 => {
            let _ = scan_mp4(input, input.len, 0, &mut parsed, want_cover);
        }
    }
    if parsed.tags.artist.is_none() {
        parsed.tags.artist = parsed.album_artist.take();
    }
    parsed
}

fn image_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\xFF\xD8\xFF") || bytes.starts_with(b"\x89PNG\r\n\x1A\n")
}

fn deunsync(bytes: &mut [u8]) -> usize {
    let mut written = 0;
    let mut after_ff = false;
    for index in 0..bytes.len() {
        let byte = bytes[index];
        if after_ff && byte == 0 {
            after_ff = false;
            continue;
        }
        bytes[written] = byte;
        written += 1;
        after_ff = byte == 0xff;
    }
    written
}

fn remember_cover<R: Read + Seek>(input: &mut Input<R>, parsed: &mut Parsed, cover: Cover) {
    if parsed.cover.is_some_and(|old| old.front || !cover.front) {
        return;
    }
    let Some(len) = cover.end.checked_sub(cover.start) else {
        return;
    };
    if len == 0 || len > MAX_COVER as u64 || input.seek_to(cover.start).is_none() {
        return;
    }
    let mut prefix = [0; 16];
    let count = len.min(prefix.len() as u64) as usize;
    if input.read_into(&mut prefix[..count], cover.end).is_none() {
        return;
    }
    let count = if cover.unsync {
        deunsync(&mut prefix[..count])
    } else {
        count
    };
    if image_signature(&prefix[..count]) {
        parsed.cover = Some(cover);
    }
}

fn read_cover<R: Read + Seek>(input: &mut Input<R>, cover: Cover) -> Option<Vec<u8>> {
    let count = cover.end.checked_sub(cover.start)?;
    if count == 0 || count > MAX_COVER as u64 {
        return None;
    }
    input.seek_to(cover.start)?;
    let mut bytes = input.bytes(count as usize, cover.end)?;
    if cover.unsync {
        let len = deunsync(&mut bytes);
        bytes.truncate(len);
    }
    image_signature(&bytes).then_some(bytes)
}

fn nonempty(mut text: String) -> Option<String> {
    while text.ends_with('\0') {
        text.pop();
    }
    (!text.is_empty()).then_some(text)
}

fn utf16(bytes: &[u8], little_endian: bool) -> String {
    let words = bytes.as_chunks::<2>().0.iter().map(|&pair| {
        if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    });
    char::decode_utf16(words)
        .map(|ch| ch.unwrap_or('\u{fffd}'))
        .collect()
}

fn id3_text(bytes: &[u8]) -> Option<String> {
    let (&encoding, bytes) = bytes.split_first()?;
    let text = match encoding {
        0 => bytes.iter().map(|&byte| char::from(byte)).collect(),
        1 => {
            if let Some(bytes) = bytes.strip_prefix(b"\xFF\xFE") {
                utf16(bytes, true)
            } else {
                utf16(bytes.strip_prefix(b"\xFE\xFF").unwrap_or(bytes), false)
            }
        }
        2 => utf16(bytes, false),
        3 => String::from_utf8_lossy(bytes).into_owned(),
        _ => return None,
    };
    nonempty(text)
}

fn syncsafe(bytes: [u8; 4]) -> Option<u32> {
    if bytes.iter().any(|byte| byte & 0x80 != 0) {
        return None;
    }
    Some(
        (u32::from(bytes[0]) << 21)
            | (u32::from(bytes[1]) << 14)
            | (u32::from(bytes[2]) << 7)
            | u32::from(bytes[3]),
    )
}

fn scan_id3<R: Read + Seek>(
    input: &mut Input<R>,
    parsed: &mut Parsed,
    want_cover: bool,
) -> Option<()> {
    let header = input.array::<10>(input.len)?;
    let version = header[3];
    if &header[..3] != b"ID3" || !(2..=4).contains(&version) || header[4] == 0xff {
        return None;
    }
    // Pre-v2.4 whole-tag unsynchronization changes physical frame offsets.
    // Reject it rather than scanning picture bodies to recover those offsets.
    if (version < 4 && header[5] & 0x80 != 0) || (version == 2 && header[5] & 0x40 != 0) {
        return None;
    }
    let size = syncsafe([header[6], header[7], header[8], header[9]])?;
    let end = input.end_after(u64::from(size), input.len)?;
    if version >= 3 && header[5] & 0x40 != 0 {
        let start = input.pos;
        let size = input.array::<4>(end)?;
        let size = if version == 4 {
            let size = syncsafe(size)?;
            if size < 6 {
                return None;
            }
            u64::from(size)
        } else {
            let size = u32::from_be_bytes(size);
            if size < 6 {
                return None;
            }
            u64::from(size) + 4
        };
        let next = start.checked_add(size)?;
        if next > end {
            return None;
        }
        input.seek_to(next)?;
    }

    let header_len = if version == 2 { 6 } else { 10 };
    while end.checked_sub(input.pos)? >= header_len {
        input.item()?;
        let mut frame = [0; 10];
        input.read_into(&mut frame[..header_len as usize], end)?;
        let id = &frame[..if version == 2 { 3 } else { 4 }];
        if !id
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            break;
        }
        let size = if version == 2 {
            u32::from_be_bytes([0, frame[3], frame[4], frame[5]])
        } else {
            let size = [frame[4], frame[5], frame[6], frame[7]];
            if version == 4 {
                syncsafe(size)?
            } else {
                u32::from_be_bytes(size)
            }
        };
        let frame_end = input.end_after(u64::from(size), end)?;
        let picture = id == b"APIC" || id == b"PIC";
        if picture {
            parsed.tags.has_cover = true;
        }
        let flags = if version == 2 { 0 } else { frame[9] };
        let unsupported = if version == 4 {
            flags & 0x0c != 0 // Compression or encryption.
        } else {
            flags & 0xc0 != 0
        };
        let unsync = version == 4 && (header[5] & 0x80 != 0 || flags & 0x02 != 0);
        let prefix = if version == 4 {
            usize::from(flags & 0x40 != 0) + 4 * usize::from(flags & 0x01 != 0)
        } else {
            usize::from(flags & 0x20 != 0)
        };
        if !unsupported {
            if picture && want_cover {
                if let Some(cover) = id3_picture(input, frame_end, version, prefix, unsync) {
                    remember_cover(input, parsed, cover);
                }
            } else if !want_cover {
                let target = if (id == b"TIT2" || id == b"TT2") && parsed.tags.title.is_none() {
                    Some(&mut parsed.tags.title)
                } else if (id == b"TPE1" || id == b"TP1") && parsed.tags.artist.is_none() {
                    Some(&mut parsed.tags.artist)
                } else if (id == b"TALB" || id == b"TAL") && parsed.tags.album.is_none() {
                    Some(&mut parsed.tags.album)
                } else {
                    None
                };
                if let Some(target) = target {
                    let mut bytes = input.bytes((size as usize).min(MAX_TEXT), frame_end)?;
                    if unsync {
                        let len = deunsync(&mut bytes);
                        bytes.truncate(len);
                    }
                    *target = bytes.get(prefix..).and_then(id3_text);
                }
            }
        }
        input.seek_to(frame_end)?;
    }
    Some(())
}

// Only used during lazy extraction. The bounded header reader handles stuffed
// bytes without allocating the MIME string or picture description.
struct Id3PictureReader<'a, R> {
    input: &'a mut Input<R>,
    end: u64,
    left: usize,
    unsync: bool,
    after_ff: bool,
}

impl<R: Read + Seek> Id3PictureReader<'_, R> {
    fn byte(&mut self) -> Option<u8> {
        loop {
            self.left = self.left.checked_sub(1)?;
            let byte = self.input.array::<1>(self.end)?[0];
            if self.unsync && self.after_ff && byte == 0 {
                self.after_ff = false;
                continue;
            }
            self.after_ff = byte == 0xff;
            return Some(byte);
        }
    }

    fn terminated(&mut self, wide: bool) -> Option<()> {
        loop {
            let first = self.byte()?;
            let second = if wide { self.byte()? } else { 0 };
            if first == 0 && second == 0 {
                return Some(());
            }
        }
    }
}

fn id3_picture<R: Read + Seek>(
    input: &mut Input<R>,
    end: u64,
    version: u8,
    prefix: usize,
    unsync: bool,
) -> Option<Cover> {
    let mut reader = Id3PictureReader {
        input,
        end,
        left: MAX_TEXT,
        unsync,
        after_ff: false,
    };
    for _ in 0..prefix {
        reader.byte()?;
    }
    let encoding = reader.byte()?;
    if encoding > 3 {
        return None;
    }
    if version == 2 {
        for _ in 0..3 {
            reader.byte()?;
        }
    } else {
        reader.terminated(false)?;
    }
    let front = reader.byte()? == 3;
    reader.terminated(encoding == 1 || encoding == 2)?;
    Some(Cover {
        start: reader.input.pos,
        end,
        unsync,
        front,
    })
}

fn scan_flac<R: Read + Seek>(
    input: &mut Input<R>,
    parsed: &mut Parsed,
    want_cover: bool,
) -> Option<()> {
    if &input.array::<4>(input.len)? != b"fLaC" {
        return None;
    }
    loop {
        input.item()?;
        let header = input.array::<4>(input.len)?;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        let end = input.end_after(u64::from(size), input.len)?;
        match header[0] & 0x7f {
            4 if !want_cover && u64::from(size) <= MAX_COMMENT_BLOCK => {
                let _ = vorbis_comments(input, end, parsed);
            }
            6 => {
                parsed.tags.has_cover = true;
                if want_cover {
                    if let Some(cover) = flac_picture(input, end) {
                        remember_cover(input, parsed, cover);
                    }
                }
            }
            _ => {}
        }
        input.seek_to(end)?;
        if header[0] & 0x80 != 0 {
            break;
        }
    }
    Some(())
}

fn vorbis_comments<R: Read + Seek>(
    input: &mut Input<R>,
    end: u64,
    parsed: &mut Parsed,
) -> Option<()> {
    let vendor_len = u32::from_le_bytes(input.array(end)?);
    input.skip(u64::from(vendor_len), end)?;
    let count = u32::from_le_bytes(input.array(end)?);
    for _ in 0..count {
        input.item()?;
        let len = u32::from_le_bytes(input.array(end)?);
        let comment_end = input.end_after(u64::from(len), end)?;
        let start = input.pos;
        let mut prefix = [0; 7];
        let count = (len as usize).min(prefix.len());
        input.read_into(&mut prefix[..count], comment_end)?;
        let target = if count >= 6
            && prefix[..6].eq_ignore_ascii_case(b"TITLE=")
            && parsed.tags.title.is_none()
        {
            Some((&mut parsed.tags.title, 6))
        } else if count >= 6
            && prefix[..6].eq_ignore_ascii_case(b"ALBUM=")
            && parsed.tags.album.is_none()
        {
            Some((&mut parsed.tags.album, 6))
        } else if count == 7
            && prefix.eq_ignore_ascii_case(b"ARTIST=")
            && parsed.tags.artist.is_none()
        {
            Some((&mut parsed.tags.artist, 7))
        } else {
            None
        };
        if let Some((target, key_len)) = target {
            input.seek_to(start + key_len)?;
            let count = (comment_end - input.pos).min(MAX_TEXT as u64) as usize;
            let bytes = input.bytes(count, comment_end)?;
            *target = nonempty(String::from_utf8_lossy(&bytes).into_owned());
        }
        input.seek_to(comment_end)?;
    }
    Some(())
}

fn flac_picture<R: Read + Seek>(input: &mut Input<R>, end: u64) -> Option<Cover> {
    let kind = u32::from_be_bytes(input.array(end)?);
    let mime_len = u32::from_be_bytes(input.array(end)?);
    input.skip(u64::from(mime_len), end)?;
    let description_len = u32::from_be_bytes(input.array(end)?);
    input.skip(u64::from(description_len), end)?;
    input.skip(16, end)?; // Width, height, depth, and indexed color count.
    let size = u32::from_be_bytes(input.array(end)?);
    Some(Cover {
        start: input.pos,
        end: input.end_after(u64::from(size), end)?,
        unsync: false,
        front: kind == 3,
    })
}

fn mp4_box<R: Read + Seek>(input: &mut Input<R>, parent_end: u64) -> Option<([u8; 4], u64)> {
    input.item()?;
    let start = input.pos;
    let size = u32::from_be_bytes(input.array(parent_end)?);
    let kind = input.array(parent_end)?;
    let size = match size {
        0 => parent_end.checked_sub(start)?,
        1 => u64::from_be_bytes(input.array(parent_end)?),
        size => u64::from(size),
    };
    let end = start.checked_add(size)?;
    if end < input.pos || end > parent_end {
        return None;
    }
    Some((kind, end))
}

fn scan_mp4<R: Read + Seek>(
    input: &mut Input<R>,
    end: u64,
    level: u8,
    parsed: &mut Parsed,
    want_cover: bool,
) -> Option<()> {
    while end.checked_sub(input.pos)? >= 8 {
        let (kind, box_end) = mp4_box(input, end)?;
        match (level, &kind) {
            (0, b"moov") => scan_mp4(input, box_end, 1, parsed, want_cover)?,
            (1, b"udta") => scan_mp4(input, box_end, 2, parsed, want_cover)?,
            (1 | 2, b"meta") => {
                input.skip(4, box_end)?; // FullBox version and flags.
                scan_mp4(input, box_end, 3, parsed, want_cover)?;
            }
            (3, b"ilst") => scan_mp4(input, box_end, 4, parsed, want_cover)?,
            (4, b"covr") => {
                parsed.tags.has_cover = true;
                if want_cover {
                    let _ = mp4_item(input, box_end, kind, parsed, true);
                }
            }
            (4, b"\xA9nam" | b"\xA9ART" | b"\xA9alb" | b"aART") if !want_cover => {
                let _ = mp4_item(input, box_end, kind, parsed, false);
            }
            _ => {}
        }
        // In particular, mdat is skipped with a relative seek, never buffered.
        input.seek_to(box_end)?;
    }
    Some(())
}

fn mp4_item<R: Read + Seek>(
    input: &mut Input<R>,
    end: u64,
    kind: [u8; 4],
    parsed: &mut Parsed,
    want_cover: bool,
) -> Option<()> {
    while end.checked_sub(input.pos)? >= 8 {
        let (child, child_end) = mp4_box(input, end)?;
        if &child == b"data" {
            let data_type = u32::from_be_bytes(input.array(child_end)?) & 0x00ff_ffff;
            input.skip(4, child_end)?; // Locale, after the four-byte type/flags.
            if want_cover {
                let cover = Cover {
                    start: input.pos,
                    end: child_end,
                    unsync: false,
                    front: false,
                };
                remember_cover(input, parsed, cover);
            } else {
                let target = match &kind {
                    b"\xA9nam" => &mut parsed.tags.title,
                    b"\xA9ART" => &mut parsed.tags.artist,
                    b"\xA9alb" => &mut parsed.tags.album,
                    b"aART" => &mut parsed.album_artist,
                    _ => return None,
                };
                if target.is_none() && matches!(data_type, 0..=2) {
                    let count = (child_end - input.pos).min(MAX_TEXT as u64) as usize;
                    let bytes = input.bytes(count, child_end)?;
                    *target = nonempty(if data_type == 2 {
                        utf16(&bytes, false)
                    } else {
                        String::from_utf8_lossy(&bytes).into_owned()
                    });
                }
            }
        }
        input.seek_to(child_end)?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PNG: &[u8] = b"\x89PNG\r\n\x1A\nsynthetic png payload";
    const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0synthetic jpeg\xFF\xD9";
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(ext: &str, bytes: &[u8]) -> Self {
            let path = std::env::temp_dir().join(format!(
                "flyplayer-tags-{}-{}.{}",
                std::process::id(),
                NEXT_FILE.fetch_add(1, Ordering::Relaxed),
                ext
            ));
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            file.write_all(bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn safe_size(size: usize) -> [u8; 4] {
        [
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]
    }

    fn frame(version: u8, id: &[u8], payload: &[u8], flags: u8) -> Vec<u8> {
        let mut bytes = id.to_vec();
        if version == 2 {
            bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        } else {
            bytes.extend_from_slice(&if version == 4 {
                safe_size(payload.len())
            } else {
                (payload.len() as u32).to_be_bytes()
            });
            bytes.extend_from_slice(&[0, flags]);
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    fn id3(version: u8, flags: u8, frames: &[Vec<u8>]) -> Vec<u8> {
        let body = frames.concat();
        let mut bytes = b"ID3".to_vec();
        bytes.extend_from_slice(&[version, 0, flags]);
        bytes.extend_from_slice(&safe_size(body.len()));
        bytes.extend_from_slice(&body);
        bytes
    }

    fn picture(version: u8, encoding: u8, kind: u8, image: &[u8]) -> Vec<u8> {
        let mut bytes = vec![encoding];
        bytes.extend_from_slice(if version == 2 { b"PNG" } else { b"image/png\0" });
        bytes.push(kind);
        bytes.push(0);
        if encoding == 1 || encoding == 2 {
            bytes.push(0);
        }
        bytes.extend_from_slice(image);
        bytes
    }

    fn unsynchronize(bytes: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        for &byte in bytes {
            result.push(byte);
            if byte == 0xff {
                result.push(0);
            }
        }
        result
    }

    fn flac_block(kind: u8, last: bool, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![kind | if last { 0x80 } else { 0 }];
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn comments(values: &[&str]) -> Vec<u8> {
        let mut bytes = 4u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"test");
        bytes.extend_from_slice(&(values.len() as u32).to_le_bytes());
        for value in values {
            bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        bytes
    }

    fn flac_picture_bytes(kind: u32, image: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_be_bytes().to_vec();
        bytes.extend_from_slice(&9u32.to_be_bytes());
        bytes.extend_from_slice(b"image/png");
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(b"test");
        bytes.extend_from_slice(&[0; 16]);
        bytes.extend_from_slice(&(image.len() as u32).to_be_bytes());
        bytes.extend_from_slice(image);
        bytes
    }

    fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    fn item(kind: &[u8; 4], data_type: u32, value: &[u8]) -> Vec<u8> {
        let mut data = data_type.to_be_bytes().to_vec();
        data.extend_from_slice(&[0; 4]);
        data.extend_from_slice(value);
        atom(kind, &atom(b"data", &data))
    }

    fn mp4(items: &[Vec<u8>]) -> Vec<u8> {
        let ilst = atom(b"ilst", &items.concat());
        let mut meta = vec![0; 4];
        meta.extend_from_slice(&ilst);
        atom(b"moov", &atom(b"udta", &atom(b"meta", &meta)))
    }

    #[test]
    fn id3_v23_utf8_utf16_and_apic() {
        let mut artist = vec![1, 0xff, 0xfe];
        for word in "Björk 🎵\0\0".encode_utf16() {
            artist.extend_from_slice(&word.to_le_bytes());
        }
        let frames = [
            frame(3, b"PRIV", b"unknown frame", 0),
            frame(3, b"TIT2", b"\x03Song title\0\0", 0),
            frame(3, b"APIC", &picture(3, 1, 3, PNG), 0),
            frame(3, b"TPE1", &artist, 0),
            frame(3, b"TALB", b"\x03Album title\0\0", 0),
        ];
        let file = Fixture::new("MP3", &id3(3, 0, &frames));
        assert_eq!(
            read_local_tags(&file.0),
            LocalTags {
                title: Some("Song title".into()),
                artist: Some("Björk 🎵".into()),
                album: Some("Album title".into()),
                has_cover: true,
            }
        );
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(PNG));
    }

    #[test]
    fn id3_v22_latin1_utf16be_and_pic_detected_by_magic() {
        let mut artist = vec![2];
        for word in "演奏者\0".encode_utf16() {
            artist.extend_from_slice(&word.to_be_bytes());
        }
        let file = Fixture::new(
            "bin",
            &id3(
                2,
                0,
                &[
                    frame(2, b"TT2", b"\0Caf\xE9\0", 0),
                    frame(2, b"TP1", &artist, 0),
                    frame(2, b"TAL", b"\0Album\xE9\0", 0),
                    frame(2, b"PIC", &picture(2, 0, 3, JPEG), 0),
                ],
            ),
        );
        let tags = read_local_tags(&file.0);
        assert_eq!(tags.title.as_deref(), Some("Café"));
        assert_eq!(tags.artist.as_deref(), Some("演奏者"));
        assert_eq!(tags.album.as_deref(), Some("Albumé"));
        assert!(tags.has_cover);
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(JPEG));
    }

    #[test]
    fn id3_v24_syncsafe_sizes_and_frame_unsynchronization() {
        let title = format!("\x03{}", "x".repeat(300));
        let mut text = vec![0];
        text.extend_from_slice(b"A\xFF\xE1\0");
        let file = Fixture::new(
            "mp3",
            &id3(
                4,
                0,
                &[
                    frame(4, b"TIT2", title.as_bytes(), 0),
                    frame(4, b"TPE1", &unsynchronize(&text), 2),
                    frame(4, b"TALB", b"\x03Album title", 0),
                    frame(4, b"APIC", &unsynchronize(&picture(4, 0, 3, JPEG)), 2),
                ],
            ),
        );
        let tags = read_local_tags(&file.0);
        assert_eq!(tags.title.as_deref(), Some(&title[1..]));
        assert_eq!(tags.artist.as_deref(), Some("Aÿá"));
        assert_eq!(tags.album.as_deref(), Some("Album title"));
        assert!(tags.has_cover);
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(JPEG));
    }

    #[test]
    fn id3_v24_tag_unsynchronization_grouping_and_data_length() {
        let mut payload = vec![9]; // Group identifier.
        let text = b"\0A\xFF\xE1\0";
        payload.extend_from_slice(&safe_size(text.len()));
        payload.extend_from_slice(text);
        let file = Fixture::new(
            "mp3",
            &id3(
                4,
                0x80,
                &[
                    frame(4, b"TIT2", &unsynchronize(&payload), 0x41),
                    frame(4, b"APIC", &unsynchronize(&picture(4, 0, 3, JPEG)), 0),
                ],
            ),
        );
        assert_eq!(read_local_tags(&file.0).title.as_deref(), Some("Aÿá"));
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(JPEG));
    }

    #[test]
    fn id3_extended_headers_and_unsupported_frames() {
        for version in [3, 4] {
            let extended = if version == 3 {
                [6u32.to_be_bytes().as_slice(), &[0; 6]].concat()
            } else {
                [safe_size(6).as_slice(), &[1, 0]].concat()
            };
            let bytes = id3(
                version,
                0x40,
                &[
                    extended,
                    frame(
                        version,
                        b"TIT2",
                        b"\x03compressed",
                        if version == 3 { 0x80 } else { 8 },
                    ),
                    frame(version, b"TIT2", b"\x03usable", 0),
                ],
            );
            let file = Fixture::new("mp3", &bytes);
            assert_eq!(read_local_tags(&file.0).title.as_deref(), Some("usable"));
        }
    }

    #[test]
    fn id3_text_encoding_edge_cases() {
        assert_eq!(id3_text(b"\0\x80\xFF\0"), Some("\u{80}ÿ".into()));
        assert_eq!(id3_text(b"\x01\xFE\xFF\0A\0\0"), Some("A".into()));
        assert_eq!(id3_text(b"\x02\0A\0"), Some("A".into()));
        assert_eq!(id3_text(b"\x02\xD8\0"), Some("�".into()));
        assert_eq!(id3_text(b"\x03\xFF"), Some("�".into()));
        assert_eq!(id3_text(b"\x03\0\0"), None);
        assert_eq!(id3_text(b"\x04text"), None);
        assert_eq!(id3_text(b""), None);
    }

    #[test]
    fn flac_comments_and_picture_with_case_insensitive_keys() {
        let bytes = [
            b"fLaC".to_vec(),
            flac_block(0, false, &[0; 34]),
            flac_block(
                4,
                false,
                &comments(&["aLbUm=Flac album\0", "tItLe=Flac song\0", "ArTiSt=Artist"]),
            ),
            flac_block(6, true, &flac_picture_bytes(3, PNG)),
            b"audio bytes".to_vec(),
        ]
        .concat();
        let file = Fixture::new("FLAC", &bytes);
        assert_eq!(
            read_local_tags(&file.0),
            LocalTags {
                title: Some("Flac song".into()),
                artist: Some("Artist".into()),
                album: Some("Flac album".into()),
                has_cover: true,
            }
        );
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(PNG));
    }

    #[test]
    fn flac_prefers_front_cover_and_falls_back_to_first_usable_picture() {
        for (kinds, expected) in [([4, 3, 3], JPEG), ([4, 4, 4], PNG)] {
            let bytes = [
                b"fLaC".to_vec(),
                flac_block(6, false, &flac_picture_bytes(kinds[0], PNG)),
                flac_block(6, false, &flac_picture_bytes(kinds[1], JPEG)),
                flac_block(6, true, &flac_picture_bytes(kinds[2], PNG)),
            ]
            .concat();
            let file = Fixture::new("unknown", &bytes);
            assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(expected));
        }
        let bytes = [
            b"fLaC".to_vec(),
            flac_block(6, false, &flac_picture_bytes(3, b"GIF89a")),
            flac_block(6, true, &flac_picture_bytes(4, PNG)),
        ]
        .concat();
        let file = Fixture::new("flac", &bytes);
        assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(PNG));
    }

    #[test]
    fn flac_rejects_wrong_magic_and_skips_oversize_comments() {
        let mut block = comments(&["TITLE=must be skipped"]);
        block.resize(MAX_COMMENT_BLOCK as usize + 1, 0);
        let mut bytes = [
            b"fLaC".to_vec(),
            flac_block(4, false, &block),
            flac_block(4, true, &comments(&["TITLE=small block"])),
        ]
        .concat();
        let file = Fixture::new("flac", &bytes);
        assert_eq!(
            read_local_tags(&file.0).title.as_deref(),
            Some("small block")
        );
        bytes[..4].copy_from_slice(b"nope");
        let file = Fixture::new("flac", &bytes);
        assert_eq!(read_local_tags(&file.0), LocalTags::default());
    }

    #[test]
    fn mp4_m4a_metadata_and_skipped_mdat() {
        let metadata = mp4(&[
            item(b"aART", 1, b"Album artist"),
            item(b"\xA9nam", 1, "MP4 title 🎵\0".as_bytes()),
            item(b"covr", 14, PNG),
            item(b"\xA9ART", 1, b"Track artist"),
            item(b"\xA9alb", 1, b"MP4 album\0"),
        ]);
        let bytes = [
            atom(b"ftyp", b"M4A \0\0\0\0"),
            atom(b"mdat", &vec![0x55; 64 * 1024]),
            metadata,
        ]
        .concat();
        for ext in ["M4A", "MP4", "bin"] {
            let file = Fixture::new(ext, &bytes);
            assert_eq!(
                read_local_tags(&file.0),
                LocalTags {
                    title: Some("MP4 title 🎵".into()),
                    artist: Some("Track artist".into()),
                    album: Some("MP4 album".into()),
                    has_cover: true,
                }
            );
            assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(PNG));
        }
    }

    #[test]
    fn mp4_album_artist_fallback_and_utf16_text() {
        let title: Vec<u8> = "Title\0"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        for items in [
            vec![item(b"aART", 1, b"Fallback"), item(b"\xA9nam", 2, &title)],
            vec![
                item(b"\xA9ART", 1, b""),
                item(b"aART", 1, b"Fallback"),
                item(b"\xA9nam", 2, &title),
            ],
        ] {
            let file = Fixture::new("m4a", &mp4(&items));
            let tags = read_local_tags(&file.0);
            assert_eq!(tags.title.as_deref(), Some("Title"));
            assert_eq!(tags.artist.as_deref(), Some("Fallback"));
            assert!(!tags.has_cover);
            assert_eq!(extract_cover_bytes(&file.0), None);
        }
    }

    #[test]
    fn mp4_extended_sizes_and_zero_size_to_eof() {
        let metadata = mp4(&[item(b"\xA9nam", 1, b"Extended"), item(b"covr", 13, JPEG)]);
        let mut extended = 1u32.to_be_bytes().to_vec();
        extended.extend_from_slice(b"mdat");
        extended.extend_from_slice(&48u64.to_be_bytes());
        extended.extend_from_slice(&[0; 32]);
        for zero_size in [false, true] {
            let mut moov = metadata.clone();
            if zero_size {
                moov[..4].fill(0);
            }
            let file = Fixture::new("m4a", &[extended.clone(), moov].concat());
            assert_eq!(read_local_tags(&file.0).title.as_deref(), Some("Extended"));
            assert_eq!(extract_cover_bytes(&file.0).as_deref(), Some(JPEG));
        }
        // An extended container, rather than just an extended skipped atom.
        let normal = mp4(&[item(b"\xA9nam", 1, b"64-bit moov")]);
        let mut extended = 1u32.to_be_bytes().to_vec();
        extended.extend_from_slice(b"moov");
        extended.extend_from_slice(&((normal.len() + 8) as u64).to_be_bytes());
        extended.extend_from_slice(&normal[8..]);
        let file = Fixture::new("mp4", &extended);
        assert_eq!(
            read_local_tags(&file.0).title.as_deref(),
            Some("64-bit moov")
        );
    }

    #[test]
    fn mp4_extension_detection_without_a_known_first_box() {
        let bytes = [
            atom(b"uuid", b"unknown"),
            mp4(&[item(b"\xA9nam", 1, b"By extension")]),
        ]
        .concat();
        let file = Fixture::new("mP4", &bytes);
        assert_eq!(
            read_local_tags(&file.0).title.as_deref(),
            Some("By extension")
        );
    }

    #[test]
    fn text_reads_are_capped_and_following_frames_remain_accessible() {
        let long = "x".repeat(MAX_TEXT * 2);
        let id3 = id3(
            3,
            0,
            &[
                frame(3, b"TIT2", format!("\x03{long}").as_bytes(), 0),
                frame(3, b"TPE1", b"\x03After large text", 0),
            ],
        );
        let file = Fixture::new("mp3", &id3);
        let tags = read_local_tags(&file.0);
        assert_eq!(tags.title.unwrap().len(), MAX_TEXT - 1);
        assert_eq!(tags.artist.as_deref(), Some("After large text"));

        let flac = [
            b"fLaC".to_vec(),
            flac_block(
                4,
                true,
                &comments(&[&format!("TITLE={long}"), "ARTIST=After large text"]),
            ),
        ]
        .concat();
        let mp4 = mp4(&[
            item(b"\xA9nam", 1, long.as_bytes()),
            item(b"\xA9ART", 1, b"After large text"),
        ]);
        for (ext, bytes) in [("flac", flac), ("m4a", mp4)] {
            let file = Fixture::new(ext, &bytes);
            let tags = read_local_tags(&file.0);
            assert_eq!(tags.title.unwrap().len(), MAX_TEXT);
            assert_eq!(tags.artist.as_deref(), Some("After large text"));
        }
    }

    #[test]
    fn cover_limit_is_inclusive_and_oversize_pictures_are_only_detected() {
        let mut image = PNG.to_vec();
        image.resize(MAX_COVER, 0);
        let at_limit = Fixture::new("m4a", &mp4(&[item(b"covr", 14, &image)]));
        assert_eq!(extract_cover_bytes(&at_limit.0).unwrap().len(), MAX_COVER);
        image.push(0);
        let oversized = [
            (
                "mp3",
                id3(3, 0, &[frame(3, b"APIC", &picture(3, 0, 3, &image), 0)]),
            ),
            (
                "flac",
                [
                    b"fLaC".to_vec(),
                    flac_block(6, true, &flac_picture_bytes(3, &image)),
                ]
                .concat(),
            ),
            ("m4a", mp4(&[item(b"covr", 14, &image)])),
        ];
        for (ext, bytes) in oversized {
            let file = Fixture::new(ext, &bytes);
            assert!(read_local_tags(&file.0).has_cover);
            assert_eq!(extract_cover_bytes(&file.0), None);
        }
    }

    #[test]
    fn album_reads_are_capped_and_following_text_remains_accessible() {
        let long = "x".repeat(MAX_TEXT * 2);
        let fixtures = [
            (
                Format::Id3,
                id3(
                    3,
                    0,
                    &[
                        frame(3, b"TALB", format!("\x03{long}").as_bytes(), 0),
                        frame(3, b"TALB", b"\x03Duplicate", 0),
                        frame(3, b"TIT2", b"\x03After album", 0),
                    ],
                ),
                MAX_TEXT - 1,
            ),
            (
                Format::Flac,
                [
                    b"fLaC".to_vec(),
                    flac_block(
                        4,
                        true,
                        &comments(&[
                            &format!("ALBUM={long}"),
                            "ALBUM=Duplicate",
                            "TITLE=After album",
                        ]),
                    ),
                ]
                .concat(),
                MAX_TEXT,
            ),
            (
                Format::Mp4,
                mp4(&[
                    item(b"\xA9alb", 1, long.as_bytes()),
                    item(b"\xA9alb", 1, b"Duplicate"),
                    item(b"\xA9nam", 1, b"After album"),
                ]),
                MAX_TEXT,
            ),
        ];
        for (format, bytes, expected_len) in fixtures {
            let file = Fixture::new("bin", &bytes);
            let mut input = guarded(&file, vec![]);
            let tags = scan(&mut input, format, false).tags;
            assert_eq!(tags.album.unwrap(), "x".repeat(expected_len));
            assert_eq!(tags.title.as_deref(), Some("After album"));
            assert!(input.reader.max_read <= MAX_TEXT);
            assert!(input.reader.bytes_read < MAX_TEXT + 256);
        }
    }

    // Actual files plus an instrumented Read/Seek implementation prove that a
    // scan never touches a picture body or media payload, even briefly.
    struct GuardedFile {
        file: File,
        forbidden: Vec<(u64, u64)>,
        bytes_read: usize,
        max_read: usize,
        relative_seeks: usize,
    }

    impl Read for GuardedFile {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let start = self.file.stream_position()?;
            let end = start + bytes.len() as u64;
            for &(first, last) in &self.forbidden {
                assert!(end <= first || start >= last, "read into forbidden payload");
            }
            self.max_read = self.max_read.max(bytes.len());
            let read = self.file.read(bytes)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl Seek for GuardedFile {
        fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
            if matches!(from, SeekFrom::Current(offset) if offset > 0) {
                self.relative_seeks += 1;
            }
            self.file.seek(from)
        }
    }

    fn guarded(file: &Fixture, forbidden: Vec<(u64, u64)>) -> Input<GuardedFile> {
        Input::new(GuardedFile {
            file: File::open(&file.0).unwrap(),
            forbidden,
            bytes_read: 0,
            max_read: 0,
            relative_seeks: 0,
        })
        .unwrap()
    }

    #[test]
    fn metadata_scans_never_read_any_picture_payload_bytes() {
        let pic = picture(3, 0, 3, PNG);
        let id3 = id3(3, 0, &[frame(3, b"APIC", &pic, 0)]);
        let flac = [
            b"fLaC".to_vec(),
            flac_block(6, true, &flac_picture_bytes(3, PNG)),
        ]
        .concat();
        let mp4 = mp4(&[item(b"covr", 14, PNG)]);
        for (format, bytes, first) in [
            (Format::Id3, id3, 20),
            (Format::Flac, flac, 8),
            (Format::Mp4, mp4, 44),
        ] {
            let file = Fixture::new("bin", &bytes);
            let mut input = guarded(&file, vec![(first, bytes.len() as u64)]);
            let detected = detect_format(&mut input, &file.0).unwrap();
            assert_eq!(
                std::mem::discriminant(&detected),
                std::mem::discriminant(&format)
            );
            assert!(scan(&mut input, detected, false).tags.has_cover);
            assert!(input.reader.bytes_read < 64);
        }
    }

    #[test]
    #[cfg(unix)] // Windows does not make sparse files through ordinary Seek.
    fn sparse_multi_gigabyte_mdat_is_skipped_without_reading_audio() {
        let mdat_size = 4u64 * 1024 * 1024 * 1024 + 16;
        let mut bytes = 1u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"mdat");
        bytes.extend_from_slice(&mdat_size.to_be_bytes());
        let file = Fixture::new("mp4", &bytes);
        {
            let mut out = fs::OpenOptions::new().write(true).open(&file.0).unwrap();
            out.seek(SeekFrom::Start(mdat_size)).unwrap();
            out.write_all(&mp4(&[item(b"\xA9nam", 1, b"After sparse audio")]))
                .unwrap();
        }
        let mut input = guarded(&file, vec![(16, mdat_size)]);
        let format = detect_format(&mut input, &file.0).unwrap();
        assert_eq!(
            scan(&mut input, format, false).tags.title.as_deref(),
            Some("After sparse audio")
        );
        assert!(input.reader.relative_seeks > 0);
        assert!(input.reader.bytes_read < 256);
        assert!(input.reader.max_read <= MAX_TEXT);
    }

    #[test]
    fn corrupt_and_truncated_headers_never_produce_covers() {
        for bytes in [
            b"".as_slice(),
            b"ID3",
            b"ID3\x03\0\0\x80\0\0\0",
            b"ID3\x05\0\0\0\0\0\0",
            b"fLaC\x86\xFF\xFF\xFF",
            b"\0\0\0\x04moov",
            b"\0\0\0\x01moov\xFF\xFF\xFF\xFF\xFF\xFF\xFF\xFF",
            b"\0\0\0\x0Cmoov\0\0\0\x08",
        ] {
            let file = Fixture::new("mp3", bytes);
            assert_eq!(extract_cover_bytes(&file.0), None);
            assert_eq!(read_local_tags(&file.0), LocalTags::default());
        }
    }

    #[test]
    fn every_truncated_fixture_prefix_is_safe() {
        let fixtures = [
            (
                "mp3",
                id3(
                    3,
                    0,
                    &[
                        frame(3, b"TIT2", b"\x03Title", 0),
                        frame(3, b"TALB", b"\x03Album", 0),
                        frame(3, b"APIC", &picture(3, 0, 3, PNG), 0),
                    ],
                ),
            ),
            (
                "flac",
                [
                    b"fLaC".to_vec(),
                    flac_block(4, false, &comments(&["TITLE=Title", "ALBUM=Album"])),
                    flac_block(6, true, &flac_picture_bytes(3, PNG)),
                ]
                .concat(),
            ),
            (
                "m4a",
                mp4(&[
                    item(b"\xA9nam", 1, b"Title"),
                    item(b"\xA9alb", 1, b"Album"),
                    item(b"covr", 14, PNG),
                ]),
            ),
        ];
        for (ext, bytes) in fixtures {
            let file = Fixture::new(ext, &[]);
            for end in 0..bytes.len() {
                fs::write(&file.0, &bytes[..end]).unwrap();
                let _ = read_local_tags(&file.0);
                assert_eq!(extract_cover_bytes(&file.0), None, "{ext} prefix {end}");
            }
        }
    }

    #[test]
    fn malformed_picture_headers_do_not_hide_valid_text() {
        let fixtures = [
            (
                "mp3",
                id3(
                    3,
                    0,
                    &[
                        frame(3, b"APIC", b"\0unterminated", 0),
                        frame(3, b"TIT2", b"\x03Title", 0),
                    ],
                ),
            ),
            (
                "flac",
                [
                    b"fLaC".to_vec(),
                    flac_block(6, false, b"bad"),
                    flac_block(4, true, &comments(&["TITLE=Title"])),
                ]
                .concat(),
            ),
            (
                "m4a",
                mp4(&[atom(b"covr", b"bad"), item(b"\xA9nam", 1, b"Title")]),
            ),
        ];
        for (ext, bytes) in fixtures {
            let file = Fixture::new(ext, &bytes);
            let tags = read_local_tags(&file.0);
            assert_eq!(tags.title.as_deref(), Some("Title"));
            assert!(tags.has_cover);
            assert_eq!(extract_cover_bytes(&file.0), None);
        }
    }

    #[test]
    fn invalid_frame_sizes_and_comment_lengths_are_bounded() {
        let bad_syncsafe = id3(4, 0, &[b"TIT2\0\0\x80\0\0\0".to_vec()]);
        let file = Fixture::new("mp3", &bad_syncsafe);
        assert_eq!(read_local_tags(&file.0), LocalTags::default());
        let file = Fixture::new("mp3", &id3(3, 0, &[b"TIT2\xFF\xFF\xFF\xFF\0\0".to_vec()]));
        assert_eq!(read_local_tags(&file.0), LocalTags::default());
        let file = Fixture::new(
            "flac",
            &[
                b"fLaC".to_vec(),
                flac_block(4, true, &u32::MAX.to_le_bytes()),
            ]
            .concat(),
        );
        assert_eq!(read_local_tags(&file.0), LocalTags::default());
    }

    #[test]
    fn header_iteration_budget_stops_pathological_empty_boxes() {
        let bytes = atom(b"free", &[]).repeat(MAX_ITEMS + 1);
        let file = Fixture::new("mp4", &bytes);
        let mut input = guarded(&file, vec![]);
        assert_eq!(
            scan(&mut input, Format::Mp4, false).tags,
            LocalTags::default()
        );
        assert_eq!(input.reader.bytes_read, MAX_ITEMS * 8);
    }

    #[test]
    fn unsupported_and_missing_files_return_empty_results() {
        let file = Fixture::new("wav", b"RIFF\0\0\0\0WAVE");
        assert_eq!(read_local_tags(&file.0), LocalTags::default());
        assert_eq!(extract_cover_bytes(&file.0), None);
        let missing = file.0.with_extension("missing");
        assert_eq!(read_local_tags(&missing), LocalTags::default());
        assert_eq!(extract_cover_bytes(&missing), None);
    }
}
