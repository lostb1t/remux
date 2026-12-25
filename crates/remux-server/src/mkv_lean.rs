//! A "lean view" of a Matroska file for the transcoder's input.
//!
//! While opening a file, ffmpeg's Matroska demuxer reads every attachment
//! (fonts, cover art) into memory and follows the SeekHead to the Tags at the
//! end of the file. Over a torrent both are downloads before the first frame:
//! attachments in front of the first cluster run to tens of MB, and a read at
//! the end of the file waits for a piece nothing else needs yet. The
//! transcoder uses neither (it burns in only bitmap subtitles, and remux's
//! probe already leaves cover art out), so the stream proxy can hand it a view
//! in which those elements are Void elements of the same span. Every other
//! byte keeps its offset, and the demuxer skips a Void with one range jump.
//!
//! Burning in a text subtitle would need the fonts: its `subtitles` filter
//! must read the plain stream link (or an extracted fonts folder), never the
//! lean view.
//!
//! [`patches`] works out the rewrite from the head of the file; [`apply`]
//! overlays it on any chunk of the body by absolute offset.

const EBML: u32 = 0x1A45_DFA3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const ATTACHMENTS: u32 = 0x1941_A469;
const TAGS: u32 = 0x1254_C367;
const CLUSTER: u32 = 0x1F43_B675;
const CUES: u32 = 0x1C53_BB6B;
const SEEK_POSITION: u32 = 0x53AC;
const VOID: u8 = 0xEC;

/// Top-level elements looked at before giving up on finding a cluster.
const MAX_ELEMENTS: usize = 64;

/// Bytes to write at `offset` in the lean view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Patch {
    pub offset: u64,
    pub bytes: Vec<u8>,
}

/// A variable-length integer at `at`: its value (marker bit kept for ids,
/// dropped for sizes) and length. `None` past the buffer or for a zero byte.
fn vint(buf: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *buf.get(at)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    let mut value = if keep_marker {
        u64::from(first)
    } else {
        u64::from(first) & ((1u64 << (8 - len)) - 1)
    };
    for k in 1..len {
        value = value << 8 | u64::from(*buf.get(at + k)?);
    }
    Some((value, len))
}

/// The header of the element at `at`: id, size and header length. `None` if
/// it runs past the buffer, the id is too long, or the size is unknown (all
/// ones), which only a live stream's segment or cluster uses.
fn element(buf: &[u8], at: usize) -> Option<(u32, u64, usize)> {
    let (id, id_len) = vint(buf, at, true)?;
    if id_len > 4 {
        return None;
    }
    let (size, size_len) = vint(buf, at + id_len, false)?;
    if size == (1u64 << (7 * size_len)) - 1 {
        return None;
    }
    Some((id as u32, size, id_len + size_len))
}

/// The header of a Void element spanning exactly `span` bytes, header
/// included. `None` if no header fits (a span under two bytes).
fn void_header(span: u64) -> Option<Vec<u8>> {
    (1..=8u32).find_map(|len| {
        let payload = span.checked_sub(1 + u64::from(len))?;
        // All ones would mean "unknown size".
        if payload >= (1u64 << (7 * len)) - 1 {
            return None;
        }
        let mut header = vec![VOID];
        let mut size = payload.to_be_bytes()[8 - len as usize..].to_vec();
        size[0] |= 0x80 >> (len - 1);
        header.extend(size);
        Some(header)
    })
}

fn void(offset: usize, span: u64) -> Option<Patch> {
    Some(Patch {
        offset: offset as u64,
        bytes: void_header(span)?,
    })
}

/// The Seek entries in a SeekHead body that point at `targets`, as
/// (offset in `body`, span).
fn seek_entries(body: &[u8], targets: &[u32]) -> Vec<(usize, u64)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some((id, size, header)) = element(body, at) {
        let span = header as u64 + size;
        if id == SEEK {
            let entry = body
                .get(at + header..)
                .unwrap_or_default();
            let entry = &entry[..entry
                .len()
                .min(usize::try_from(size).unwrap_or(usize::MAX))];
            let mut child = 0;
            while let Some((cid, csize, cheader)) = element(entry, child) {
                if cid == SEEK_ID {
                    let start = child + cheader;
                    let target = usize::try_from(csize)
                        .ok()
                        .and_then(|len| start.checked_add(len))
                        .and_then(|end| entry.get(start..end))
                        .filter(|raw| raw.len() <= 4)
                        .map(|raw| {
                            raw.iter()
                                .fold(0u32, |acc, b| acc << 8 | u32::from(*b))
                        });
                    if target.is_some_and(|t| targets.contains(&t)) {
                        found.push((at, span));
                    }
                    break;
                }
                let Some(next) = usize::try_from(csize)
                    .ok()
                    .and_then(|len| (child + cheader).checked_add(len))
                else {
                    break;
                };
                child = next;
            }
        }
        let Some(next) = usize::try_from(span)
            .ok()
            .and_then(|span| at.checked_add(span))
        else {
            break;
        };
        at = next;
    }
    found
}

/// The patches that make the lean view, from the first bytes of the file.
/// Empty for anything that is not Matroska, or when nothing needs hiding.
/// Looks only at element headers inside `head`; the Attachments themselves
/// may run far past it.
pub(crate) fn patches(head: &[u8]) -> Vec<Patch> {
    let mut out = Vec::new();
    let Some(mut at) = segment_data_start(head) else {
        return out;
    };
    for _ in 0..MAX_ELEMENTS {
        let Some((id, size, header)) = element(head, at) else {
            break;
        };
        let span = header as u64 + size;
        match id {
            CLUSTER => break,
            ATTACHMENTS => out.extend(void(at, span)),
            SEEK_HEAD => {
                let body = usize::try_from(size)
                    .ok()
                    .and_then(|size| (at + header).checked_add(size))
                    .and_then(|end| head.get(at + header..end));
                if let Some(body) = body {
                    out.extend(
                        seek_entries(body, &[TAGS, ATTACHMENTS])
                            .into_iter()
                            .filter_map(|(offset, span)| {
                                void(at + header + offset, span)
                            }),
                    );
                }
            }
            _ => {}
        }
        let Some(next) = usize::try_from(span)
            .ok()
            .and_then(|span| at.checked_add(span))
        else {
            break;
        };
        at = next;
    }
    out
}

/// Where the Segment's children start: past the EBML header and the
/// Segment's own header. Seek positions count from here.
fn segment_data_start(head: &[u8]) -> Option<usize> {
    let (EBML, size, header) = element(head, 0)? else {
        return None;
    };
    let at = usize::try_from(size)
        .ok()?
        .checked_add(header)?;
    // The segment's own size may be unknown; only its header matters.
    let (id, id_len) = vint(head, at, true)?;
    if id != u64::from(SEGMENT) {
        return None;
    }
    let (_, size_len) = vint(head, at + id_len, false)?;
    Some(at + id_len + size_len)
}

/// The SeekPosition of the Seek entry in a SeekHead body that points at
/// `target`.
fn seek_position(body: &[u8], target: u32) -> Option<u64> {
    let (offset, span) = seek_entries(body, &[target])
        .into_iter()
        .next()?;
    let entry = body.get(offset..offset + usize::try_from(span).ok()?)?;
    let (_, _, header) = element(entry, 0)?;
    let mut child = header;
    while let Some((id, size, cheader)) = element(entry, child) {
        let start = child + cheader;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if id == SEEK_POSITION {
            let raw = entry.get(start..end)?;
            if raw.is_empty() || raw.len() > 8 {
                return None;
            }
            return Some(
                raw.iter()
                    .fold(0u64, |acc, b| acc << 8 | u64::from(*b)),
            );
        }
        child = end;
    }
    None
}

/// Where the Cues (the seek index) start in the file, from the SeekHead in
/// the first bytes. ffmpeg reads them on every input seek, and muxers put
/// them at the end of the file.
pub(crate) fn cues_offset(head: &[u8]) -> Option<u64> {
    let data = segment_data_start(head)?;
    let mut at = data;
    for _ in 0..MAX_ELEMENTS {
        let (id, size, header) = element(head, at)?;
        match id {
            CLUSTER => return None,
            SEEK_HEAD => {
                let body = head.get(
                    at + header
                        ..(at + header).checked_add(usize::try_from(size).ok()?)?,
                )?;
                return seek_position(body, CUES)?.checked_add(data as u64);
            }
            _ => {}
        }
        at = at.checked_add(usize::try_from(header as u64 + size).ok()?)?;
    }
    None
}

/// The span of the Cues element whose first bytes are `start`, header
/// included. `None` if `start` is not a Cues element.
pub(crate) fn cues_span(start: &[u8]) -> Option<u64> {
    match element(start, 0)? {
        (CUES, size, header) => size.checked_add(header as u64),
        _ => None,
    }
}

/// Whether any patch overlaps `len` bytes at `offset`.
pub(crate) fn touches(patches: &[Patch], offset: u64, len: u64) -> bool {
    patches
        .iter()
        .any(|p| {
            p.offset < offset + len
                && offset
                    < p.offset
                        + p.bytes
                            .len() as u64
        })
}

/// Overlays `patches` on `chunk`, which starts at `offset` in the file.
pub(crate) fn apply(patches: &[Patch], offset: u64, chunk: &mut [u8]) {
    let end = offset + chunk.len() as u64;
    for patch in patches {
        let patch_end = patch.offset
            + patch
                .bytes
                .len() as u64;
        let (lo, hi) = (
            patch
                .offset
                .max(offset),
            patch_end.min(end),
        );
        if lo < hi {
            chunk[(lo - offset) as usize..(hi - offset) as usize].copy_from_slice(
                &patch.bytes
                    [(lo - patch.offset) as usize..(hi - patch.offset) as usize],
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_bytes(id: u32) -> Vec<u8> {
        let bytes = id.to_be_bytes();
        let skip = bytes
            .iter()
            .position(|b| *b != 0)
            .unwrap();
        bytes[skip..].to_vec()
    }

    fn size_bytes(size: u64) -> Vec<u8> {
        let len = (1..=8u32)
            .find(|len| size < (1u64 << (7 * len)) - 1)
            .unwrap();
        let mut out = size.to_be_bytes()[8 - len as usize..].to_vec();
        out[0] |= 0x80 >> (len - 1);
        out
    }

    fn el(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = id_bytes(id);
        out.extend(size_bytes(payload.len() as u64));
        out.extend(payload);
        out
    }

    fn seek(target: u32) -> Vec<u8> {
        let mut body = el(SEEK_ID, &id_bytes(target));
        body.extend(el(0x53AC, &[0x10, 0x00]));
        el(SEEK, &body)
    }

    const INFO: u32 = 0x1549_A966;
    const TRACKS: u32 = 0x1654_AE6B;
    const CHAPTERS: u32 = 0x1043_A770;

    /// A file laid out like the releases that prompted this: attachments in
    /// front of the first cluster, Tags and Cues reached through the SeekHead.
    fn sample() -> (Vec<u8>, usize) {
        let mut file = el(EBML, &el(0x4282, b"matroska"));
        // Segment of unknown size, as muxers write while streaming.
        file.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        let mut seek_head = seek(INFO);
        seek_head.extend(seek(TAGS));
        seek_head.extend(seek(ATTACHMENTS));
        seek_head.extend(seek(CUES));
        file.extend(el(SEEK_HEAD, &seek_head));
        file.extend(el(INFO, &[0u8; 20]));
        file.extend(el(TRACKS, &[0u8; 40]));
        let attachments_at = file.len();
        file.extend(el(ATTACHMENTS, &vec![0xAAu8; 5000]));
        file.extend(el(CHAPTERS, &[0u8; 10]));
        file.extend(el(CLUSTER, &[0u8; 100]));
        (file, attachments_at)
    }

    /// Top-level (id, offset, span) after the segment header.
    fn top_level(file: &[u8]) -> Vec<(u32, usize, u64)> {
        let (_, size, header) = element(file, 0).unwrap();
        let mut at = header + size as usize + 12;
        let mut out = Vec::new();
        while let Some((id, size, header)) = element(file, at) {
            out.push((id, at, header as u64 + size));
            at += header + size as usize;
        }
        out
    }

    #[test]
    fn finds_the_cues_through_the_seek_head() {
        let (file, _) = sample();
        // Seek positions count from the Segment's data: past the EBML
        // header and the 12-byte Segment header.
        let data = el(EBML, &el(0x4282, b"matroska")).len() + 12;
        assert_eq!(cues_offset(&file), Some(data as u64 + 0x1000));
        // The lean view leaves the Cues entry alone, so it still finds them.
        let mut lean = file.clone();
        apply(&patches(&file), 0, &mut lean);
        assert_eq!(cues_offset(&lean), cues_offset(&file));
    }

    #[test]
    fn no_cues_without_a_seek_entry_for_them() {
        let mut file = el(EBML, &el(0x4282, b"matroska"));
        file.extend([
            0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ]);
        let mut no_cues = file.clone();
        no_cues.extend(el(SEEK_HEAD, &seek(INFO)));
        assert_eq!(cues_offset(&no_cues), None);
        // A cluster before any SeekHead ends the search.
        file.extend(el(CLUSTER, &[0u8; 10]));
        file.extend(el(SEEK_HEAD, &seek(CUES)));
        assert_eq!(cues_offset(&file), None);
        assert_eq!(cues_offset(b"\x00\x00\x00\x18ftypisom"), None);
        assert_eq!(cues_offset(&[]), None);
    }

    #[test]
    fn cues_span_reads_the_element_header() {
        let cues = el(CUES, &vec![0u8; 300]);
        assert_eq!(cues_span(&cues[..8]), Some(cues.len() as u64));
        assert_eq!(cues_span(&el(CLUSTER, &[0u8; 10])), None);
        assert_eq!(cues_span(&cues[..2]), None);
    }

    #[test]
    fn hides_attachments_and_the_seek_entries_for_them_and_tags() {
        let (file, attachments_at) = sample();
        let found = patches(&file);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found
                .iter()
                .any(|p| p.offset == attachments_at as u64)
        );

        let mut lean = file.clone();
        apply(&found, 0, &mut lean);
        let before = top_level(&file);
        let after = top_level(&lean);
        // Same elements at the same offsets, the attachments now a Void.
        assert_eq!(before.len(), after.len());
        for (b, a) in before
            .iter()
            .zip(&after)
        {
            assert_eq!((b.1, b.2), (a.1, a.2));
            let expect = if b.0 == ATTACHMENTS {
                u32::from(VOID)
            } else {
                b.0
            };
            assert_eq!(a.0, expect);
        }
        // The SeekHead keeps Info and Cues; Tags and Attachments are Void.
        let (_, seek_head_at, _) = after[0];
        let (_, size, header) = element(&lean, seek_head_at).unwrap();
        let body = &lean[seek_head_at + header..seek_head_at + header + size as usize];
        let mut ids = Vec::new();
        let mut at = 0;
        while let Some((id, size, header)) = element(body, at) {
            ids.push(id);
            at += header + size as usize;
        }
        assert_eq!(at, body.len());
        assert_eq!(ids, [SEEK, u32::from(VOID), u32::from(VOID), SEEK]);
        // Nothing outside the patched headers changed.
        let changed = file
            .iter()
            .zip(&lean)
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            changed
                <= found
                    .iter()
                    .map(|p| p
                        .bytes
                        .len())
                    .sum()
        );
    }

    #[test]
    fn a_head_that_ends_inside_the_attachments_still_hides_them() {
        let (file, attachments_at) = sample();
        let found = patches(&file[..attachments_at + 16]);
        assert!(
            found
                .iter()
                .any(|p| p.offset == attachments_at as u64)
        );
    }

    #[test]
    fn leaves_other_files_alone() {
        assert!(patches(b"\x00\x00\x00\x20ftypisom").is_empty());
        assert!(patches(b"").is_empty());
        // Matroska with nothing to hide.
        let mut file = el(EBML, &el(0x4282, b"matroska"));
        file.extend(el(
            SEGMENT,
            &[el(INFO, &[0u8; 4]), el(CLUSTER, &[0u8; 4])].concat(),
        ));
        assert!(patches(&file).is_empty());
    }

    #[test]
    fn truncated_or_garbled_heads_do_not_panic() {
        let (file, _) = sample();
        for n in 0..file.len() {
            let _ = patches(&file[..n]);
        }
        let mut garbled = file.clone();
        for i in (0..garbled.len()).step_by(7) {
            garbled[i] = garbled[i]
                .wrapping_mul(31)
                .wrapping_add(7);
            let _ = patches(&garbled);
        }
    }

    #[test]
    fn applying_chunk_by_chunk_matches_applying_at_once() {
        let (file, _) = sample();
        let found = patches(&file);
        let mut whole = file.clone();
        apply(&found, 0, &mut whole);
        for chunk_len in [1, 2, 3, 7, 64, 4096] {
            let mut pieced = Vec::new();
            for (i, chunk) in file
                .chunks(chunk_len)
                .enumerate()
            {
                let offset = (i * chunk_len) as u64;
                let mut chunk = chunk.to_vec();
                if touches(&found, offset, chunk.len() as u64) {
                    apply(&found, offset, &mut chunk);
                }
                pieced.extend(chunk);
            }
            assert_eq!(pieced, whole, "chunk length {chunk_len}");
        }
    }

    #[test]
    fn void_headers_span_exactly() {
        for span in (2..400u64).chain([16_383, 16_384, 45_230_845, 1 << 40]) {
            let header = void_header(span).unwrap();
            let (id, size, len) = element(&header, 0).unwrap();
            assert_eq!(id, u32::from(VOID));
            assert_eq!(len as u64 + size, span, "span {span}");
        }
        assert!(void_header(1).is_none());
    }
}
